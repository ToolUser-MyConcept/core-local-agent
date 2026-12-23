import {
  Component,
  useCallback,
  useEffect,
  useRef,
  useState,
  type ReactNode,
} from "react";
import {
  api,
  autostartSet,
  autostartStatus,
  hideSelf,
  initApi,
  quitApp,
  showWindow,
  startDragSelf,
  type Candidate,
  type CoreEvent,
  type CoreState,
} from "./api";
import { t, type Lang } from "./i18n";

/* 能量球动效页（原 computer_soul_voice_ui.html）以 iframe 嵌入，
   经 window.ComputerSoulAgent.setState 驱动状态；纯黑模式供语音窗。 */
function Orb({ state, black }: { state: string; black?: boolean }) {
  const ref = useRef<HTMLIFrameElement>(null);
  const apply = useCallback(() => {
    const w = ref.current?.contentWindow as
      | (Window & {
          ComputerSoulAgent?: {
            setState(s: string): void;
            setTransparentMode(b: boolean): void;
          };
        })
      | undefined;
    w?.ComputerSoulAgent?.setTransparentMode(Boolean(black));
    w?.ComputerSoulAgent?.setState(state);
  }, [state, black]);
  useEffect(apply, [apply]);
  return (
    <iframe
      ref={ref}
      className="orb"
      src="orb/index.html"
      title="orb"
      onLoad={apply}
    />
  );
}

import { TaskProgress, type Progress } from "./TaskProgress";

interface Msg {
  progress?: Progress;
  role: "user" | "assistant" | "system";
  text: string;
  date?: string;
}

type HistTab = "today" | "yesterday" | "earlier";

interface Approval {
  id: string;
  title: string;
  detail: string;
  cacheable?: boolean;
  task_scope?: string;
  voice_once?: boolean;
}

/** 事件轮询：状态、审批、语音状态统一从 Python 服务拉取。 */
function useEvents(onEvent: (e: CoreEvent) => void, enabled: boolean) {
  const seq = useRef(0);
  const handler = useRef(onEvent);
  handler.current = onEvent;
  useEffect(() => {
    if (!enabled) return;
    let alive = true;
    const tick = async () => {
      try {
        const r = await api.events(seq.current);
        seq.current = r.seq;
        r.events.forEach((e) => handler.current(e));
      } catch {
        /* 服务暂不可达，下一轮再试 */
      }
    };
    const timer = setInterval(() => alive && tick(), 600);
    tick();
    return () => {
      alive = false;
      clearInterval(timer);
    };
  }, [enabled]);
}

function useCoreState() {
  const [state, setState] = useState<CoreState | null>(null);
  const [down, setDown] = useState(false);
  const refresh = useCallback(async () => {
    try {
      setState(await api.state());
      setDown(false);
    } catch {
      setDown(true);
    }
  }, []);
  useEffect(() => {
    let alive = true;
    initApi()
      .then(() => {
        if (alive) refresh();
      })
      .catch(() => alive && setDown(true));
    // 服务晚就绪/短暂不可达时自动重试，不把未连接状态钉死
    const timer = setInterval(() => {
      if (alive) refresh();
    }, 3000);
    return () => {
      alive = false;
      clearInterval(timer);
    };
  }, [refresh]);
  return { state, setState, down, refresh };
}

/* ---------------------------------------------------------------- 面板 */
function Panel() {
  const { state, down, refresh } = useCoreState();
  const lang: Lang = state?.language ?? "zh";
  const [groups, setGroups] = useState<Record<HistTab, Msg[]>>({
    today: [],
    yesterday: [],
    earlier: [],
  });
  const [histTab, setHistTab] = useState<HistTab>("today");
  const [view, setView] = useState<"chat" | "history">("chat");
  // 主聊天区只显示本次开机会话（/history 的 messages）；上次开机的
  // 对话只在聊天记录页按日期分组查看，重启后不续聊、不占上下文。
  const [current, setCurrent] = useState<Msg[]>([]);
  const msgs = view === "history" ? groups[histTab] : current;
  const [input, setInput] = useState("");
  const [status, setStatus] = useState("");
  const [busy, setBusy] = useState(false);
  const [progress, setProgress] = useState<Progress | null>(null);
  const follow = useRef(true);
  const currentJob = useRef<string>("");
  const stopRequested = useRef(false);
  const stopTask = async () => {
    stopRequested.current = true;
    setStatus("正在停止…");
    const id = currentJob.current;
    if (!id) return;
    try {
      const res = await api.cancelChat(id);
      if (!res.ok) throw new Error("取消请求未确认");
    } catch {
      if (currentJob.current === id) {
        stopRequested.current = false;
        setStatus("停止请求失败，请重试");
      }
    }
  };
  const [approval, setApproval] = useState<Approval | null>(null);
  const [orbState, setOrbState] = useState("idle");
  const scrollRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!state) return;
    api
      .history()
      .then((h) => {
        const conv = (
          arr?: { role: string; content: string; date?: string }[] | null,
        ): Msg[] =>
          (arr ?? []).map((m) => ({
            role: m.role === "user" ? "user" : "assistant",
            text: m.content ?? "",
            date: m.date,
          }));
        setCurrent(conv(h?.messages));
        if (h?.groups) {
          setGroups({
            today: conv(h.groups.today),
            yesterday: conv(h.groups.yesterday),
            earlier: conv(h.groups.earlier),
          });
        }
      })
      .catch(() => {});
    // 只在首次拿到状态时载入历史
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [state !== null]);

  useEffect(() => {
    if (follow.current) scrollRef.current?.scrollTo({ top: 1e9 });
  }, [msgs, status, progress?.steps.length, progress?.phase]);

  // 第二阶段：轮询 Rust 审批注册表
  useEffect(() => {
    if (!state) return;
    let alive = true;
    const timer = setInterval(async () => {
      const pending = await api.gatePending().catch(() => []);
      if (!alive) return;
      if (pending.length > 0) {
        setApproval((cur) =>
          cur && pending.some((p) => p.id === cur.id)
            ? cur
            : { id: pending[0].id, title: pending[0].title, detail: pending[0].detail, cacheable: pending[0].cacheable, voice_once: pending[0].voice_once, task_scope: pending[0].task_scope },
        );
      }
    }, 800);
    return () => {
      alive = false;
      clearInterval(timer);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [state !== null]);

  useEvents((e) => {

    if (e.type === "approval")
      setApproval({
        id: String(e.id),
        title: String(e.title ?? ""),
        detail: String(e.detail ?? ""),
      });
    if (e.type === "approval_done") setApproval(null);
    if (e.type === "voice_state") setOrbState(String(e.state ?? "idle"));
    if (e.type === "settings") refresh();
  }, state !== null);

  const send = () => void sendText(input);
  const sendText = async (raw: string) => {
    const text = raw.trim();
    if (!text || busy) return;
    follow.current = true;
    setInput("");
    setHistTab("today");
    setCurrent((m) => [...m, { role: "user", text }]);
    setGroups((g) => ({ ...g, today: [...g.today, { role: "user", text }] }));
    setBusy(true);
    setProgress({phase:"sending", elapsed:0, steps:[]});
    setStatus("");
    let latest: Progress | undefined;
    try {
      const { job } = await api.chat(text);
      currentJob.current = job;
      if (stopRequested.current) await stopTask();
      for (;;) {
        const rec = await api.job(job);
        latest = {phase:rec.phase,elapsed:rec.elapsed,steps:rec.steps};
        if (rec.status === "done" || rec.status === "error") {
          const msg: Msg = rec.status === "done"
            ? {role:"assistant",text:rec.answer,progress:latest}
            : {role:"system",text:rec.error,progress:latest};
          setCurrent(m => [...m,msg]);
          setGroups(g => ({...g,today:[...g.today,msg]}));
          break;
        }
        setProgress(latest);
        await new Promise((r) => setTimeout(r, 500));
      }
    } catch (err) {
      const errText = err instanceof Error ? err.message : String(err);
      const msg: Msg = {role:"system",text:errText,progress:latest && {
        ...latest,phase:"error",steps:latest.steps.map(s=>s.state==="running"?{...s,state:"incomplete"}:s)
      }};
      setCurrent(m => [...m,msg]);
      setGroups(g => ({...g,today:[...g.today,msg]}));
    } finally {
      currentJob.current = "";
      stopRequested.current = false;
      setBusy(false);
      setStatus("");
      setProgress(null);
    }
  };

  const decide = async (approved: boolean) => {
    if (!approval) return;
    const id = approval.id;
    setApproval(null);
    await api.approve(id, approved).catch(() => {});
  };

  const genericPerceptionChips = [
    t("suggest_what_doing", lang),
    t("suggest_summarize", lang),
  ];
  // AI 快捷建议：后端按场景生成/缓存/节流，/state 轮询带回。
  // 感知未生成或失败时回退通用按钮；回复由智能体按语境判断 0-3 条，
  // 0 条/未生成/失败一律不显示，不硬塞通用款。
  const perceptionChips =
    (state?.perception_suggestions?.length ?? 0) >= 2
      ? state!.perception_suggestions!.slice(0, 2)
      : genericPerceptionChips;
  const aiReplyChips =
    state?.reply_suggestions && state.reply_suggestions.length > 0
      ? state.reply_suggestions.slice(0, 3)
      : null;
  const lastAssistantIdx = msgs.reduce(
    (acc, m, i) => (m.role === "assistant" ? i : acc),
    -1,
  );

  // 面板可见且感知场景变化时请后端生成场景快捷对话；
  // pending/throttled 时 30 秒后重试（后端最短间隔节流、走后台预算）。
  const perception = state?.perception ?? "";
  useEffect(() => {
    if (!perception || view !== "chat") return;
    let alive = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const tick = async () => {
      if (!alive) return;
      if (document.hidden) {
        timer = setTimeout(tick, 30000);
        return;
      }
      try {
        const r = await api.suggestions("perception");
        if (!alive) return;
        if (r.source === "pending" || r.source === "throttled") {
          timer = setTimeout(tick, 30000);
        } else {
          refresh();
        }
      } catch {
        /* 服务暂不可达，/state 轮询会再带状态 */
      }
    };
    tick();
    return () => {
      alive = false;
      if (timer) clearTimeout(timer);
    };
  }, [perception, view, refresh]);

  // AI 回复后同机制生成推荐回复（缓存键=该轮问答，重复打开不重复烧）
  const lastAssistantText =
    lastAssistantIdx >= 0 ? msgs[lastAssistantIdx].text : "";
  useEffect(() => {
    if (!lastAssistantText || view !== "chat") return;
    let alive = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const tick = async () => {
      if (!alive) return;
      if (document.hidden) {
        timer = setTimeout(tick, 30000);
        return;
      }
      try {
        const r = await api.suggestions("reply");
        if (!alive) return;
        if (r.source === "pending" || r.source === "throttled") {
          timer = setTimeout(tick, 30000);
        } else {
          refresh();
        }
      } catch {
        /* 同上 */
      }
    };
    tick();
    return () => {
      alive = false;
      if (timer) clearTimeout(timer);
    };
  }, [lastAssistantText, view, refresh]);

  return (
    <div className="panel floating">
      {view === "chat" && (
        <div className="orb-circle-top" aria-hidden="true">
          <Orb state={busy ? "listening" : orbState} black />
        </div>
      )}
      <header className="identity-row" data-tauri-drag-region>
        <span className="title">
          {t("app_name", lang)}
          <span className="deep"> · {t("deep_perception", lang)}</span>
        </span>
        <span className="topbar-actions">
          <button onClick={() => setView(view === "history" ? "chat" : "history")}>
            {t("chat_history", lang)}
          </button>
          <button onClick={() => showWindow("settings")} title={t("settings", lang)} aria-label={t("settings", lang)}>⚙</button>
          <button onClick={hideSelf} title="Esc" aria-label="close">×</button>
        </span>
      </header>
      <div className="battery-row" data-tauri-drag-region>
        <span title={state?.batteries?.mouse?.name ?? ""}>
          🖱 {t("mouse_battery", lang)} {batteryText(state?.batteries?.mouse, lang)}
        </span>
        <span title={state?.batteries?.keyboard?.name ?? ""}>
          ⌨ {t("keyboard_battery", lang)} {batteryText(state?.batteries?.keyboard, lang)}
        </span>
      </div>
      {view === "history" ? (
        <>
          <div className="hist-head acrylic">
            <button onClick={() => setView("chat")}>← {t("back", lang)}</button>
            <span>{t("chat_history", lang)}</span>
          </div>
          <nav className="hist-tabs acrylic">
            {(
              [
                ["today", "hist_today"],
                ["yesterday", "hist_yesterday"],
                ["earlier", "hist_earlier"],
              ] as [HistTab, string][]
            ).map(([key, label]) => (
              <button
                key={key}
                className={histTab === key ? "on" : ""}
                onClick={() => setHistTab(key)}
              >
                {t(label, lang)}
                {groups[key].length > 0 ? ` (${groups[key].length})` : ""}
              </button>
            ))}
          </nav>
        </>
      ) : (
        <div className="perception">
          <div className="perception-pill acrylic">
            <span aria-hidden="true">👁</span>
            <span className="perception-text">
              {t("screen_perception", lang)}：{state?.perception || t("perception_none", lang)}
            </span>
          </div>
          <div className="chip-row">
            {perceptionChips.map((c) => (
              <button key={c} className="chip acrylic" disabled={busy} onClick={() => void sendText(c)}>
                {c}
              </button>
            ))}
          </div>
        </div>
      )}
      <div className="messages" ref={scrollRef} onScroll={e=>{
        const el=e.currentTarget;
        follow.current=el.scrollHeight-el.scrollTop-el.clientHeight<44;
      }}>
        {down && <div className="msg system">{t("service_down", lang)}</div>}
        {state && !state.has_key && (
          <div className="msg system">{t("no_key_note", lang)}</div>
        )}
        {msgs.length === 0 && view === "history" && histTab !== "today" && (
          <div className="msg system">{t("hist_empty", lang)}</div>
        )}
        {msgs.map((m, i) => (
          <div key={i} style={{ display: "contents" }}>
            {m.date && m.date !== msgs[i - 1]?.date && (
              <div className="date-sep">{m.date}</div>
            )}
            {m.progress && <TaskProgress data={m.progress} lang={lang} />}
            <div className={`msg ${m.role}`}>
              {m.text}
              {view === "chat" && i === lastAssistantIdx && aiReplyChips && (
                <span className="reply-chips">
                  {aiReplyChips.map((c) => (
                    <button key={c} className="chip small" disabled={busy} onClick={() => void sendText(c)}>
                      {c}
                    </button>
                  ))}
                </span>
              )}
            </div>
          </div>
        ))}
        {view==="chat" && busy && progress &&
          <TaskProgress data={progress} live status={status} lang={lang} />}
      </div>
      {view === "chat" && (
        <footer className="composer acrylic">
          <textarea
            value={input}
            rows={2}
            placeholder={t("input_hint", lang)}
            onChange={(e) => setInput(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && !e.shiftKey) {
                e.preventDefault();
                send();
              } else if (e.key === "Escape") {
                hideSelf();
              }
            }}
          />
          <button className="send" onClick={busy ? () => void stopTask() : send} aria-label={busy ? "停止" : t("send", lang)} title={busy ? "停止当前任务" : t("send", lang)}>
            {busy ? "■" : "➜"}
          </button>
        </footer>
      )}
      {/* 审批一律走屏幕正中间的独立请求窗（2026-12-16 用户定），面板内不再弹 */}
    </div>
  );
}

/* ---------------------------------------------------------------- 设置 */
// edge-tts 实际可用的中文神经语音（与 Rust EDGE_VOICES 同表）
const EDGE_VOICES: [string, string][] = [
  ["zh-CN-XiaoxiaoNeural", "晓晓 · 温暖女声"],
  ["zh-CN-XiaoyiNeural", "晓伊 · 活泼女声"],
  ["zh-CN-YunxiNeural", "云希 · 阳光男声"],
  ["zh-CN-YunjianNeural", "云健 · 激昂男声"],
  ["zh-CN-YunyangNeural", "云扬 · 专业男声"],
  ["zh-CN-YunxiaNeural", "云夏 · 可爱男声"],
  ["zh-CN-liaoning-XiaobeiNeural", "晓北 · 东北话女声"],
  ["zh-CN-shaanxi-XiaoniNeural", "晓妮 · 陕西话女声"],
];

// 电量三态：有百分比 / 已连接但系统不报电量 / 暂未连接（外设没接）。
// 旧版一律「不可用」，用户误以为接管能力不可用（2026-12-16 测验）。
function batteryText(
  b: { percent: number | null; status?: string } | null | undefined,
  lang: Lang,
): string {
  if (!b || b.status === "checking") return lang === "zh" ? "检测中" : "checking";
  if (b.status === "unavailable") return t("battery_unavailable", lang);
  if (typeof b.percent === "number") return `${b.percent}%`;
  if (b?.status === "connected_no_battery") return t("battery_unknown", lang);
  return t("battery_not_connected", lang);
}

function Settings() {
  const { state, setState, down, refresh } = useCoreState();
  const lang: Lang = state?.language ?? "zh";
  const [keyInput, setKeyInput] = useState("");
  const [provider, setProvider] = useState("");
  const [keyMsg, setKeyMsg] = useState("");
  const [verifying, setVerifying] = useState(false);
  const [cands, setCands] = useState<Candidate[]>([]);
  const [candsOpen, setCandsOpen] = useState(false);
  const [candCat, setCandCat] = useState("全部");
  const [modelInput, setModelInput] = useState("");
  const [ttsMsg, setTtsMsg] = useState("");
  const [allowInput, setAllowInput] = useState("");
  const [allowMsg, setAllowMsg] = useState("");
  const [autostart, setAutostart] = useState<boolean | null>(null);
  useEffect(() => {
    autostartStatus().then(setAutostart).catch(() => setAutostart(null));
  }, []);

  const loadCands = useCallback(() => {
    api.candidates().then((r) => setCands(r.candidates)).catch(() => {});
  }, []);
  useEffect(() => {
    if (state) {
      loadCands();
      setModelInput(state.model);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [state !== null]);

  useEvents((e) => {
    if (e.type === "settings") refresh();
  }, state !== null);

  if (down) return <div className="settings"><p>{t("service_down", lang)}</p></div>;
  if (!state) return <div className="settings"><p>…</p></div>;

  const patch = async (p: Record<string, unknown>) => {
    setState(await api.settings(p));
  };

  const switchKey = async () => {
    if (!keyInput.trim() || verifying) return;
    setVerifying(true);
    setKeyMsg("");
    try {
      const r = await api.apiKey(keyInput.trim(), provider || undefined);
      if (r.ok && r.state) {
        setState(r.state);
        setKeyInput("");
        setKeyMsg(
          `✓ 已切换：${r.state.provider_label} · ${r.state.model}` +
            (r.restarting ? "，正在自动重启…" : ""),
        );
      } else if (r.need_provider) {
        setKeyMsg(t("need_provider", lang));
      } else {
        setKeyMsg(r.error ?? "✗");
      }
    } catch (err) {
      setKeyMsg(err instanceof Error ? err.message : String(err));
    } finally {
      setVerifying(false);
    }
  };

  // 试听必须有反馈：请求失败（如路由 404）不能静默没反应。
  const preview = async (sel: Record<string, unknown>) => {
    setTtsMsg(lang === "zh" ? "试听中…" : "Playing…");
    try {
      await api.voicePreview(sel);
      setTtsMsg(lang === "zh" ? "正在播放试听" : "Preview playing");
    } catch (err) {
      setTtsMsg(
        (lang === "zh" ? "试听失败：" : "Preview failed: ") +
          (err instanceof Error ? err.message : String(err)),
      );
    }
  };

  const decideCand = async (id: string, confirm: boolean) => {
    await api.decideCandidate(id, confirm).catch(() => {});
    loadCands();
    refresh();
  };

  return (
    <div className="settings">
      <header className="settings-head" data-tauri-drag-region>
        <div>
          <h1>{t("settings_title", lang)}</h1>
          <p>{t("settings_sub", lang)}</p>
          {state.version && (
            <p className="note">
              v{state.version}
              {state.build_hash ? ` · ${state.build_hash}` : ""}
              {state.build_time
                ? ` · ${new Date(state.build_time * 1000).toLocaleString()}`
                : ""}
            </p>
          )}
        </div>
        <button onClick={hideSelf}>×</button>
      </header>

      <section className="card">
        <h2>{t("language", lang)}</h2>
        <p className="note">{t("language_note", lang)}</p>
        <div className="seg">
          {(["zh", "en"] as Lang[]).map((l) => (
            <button
              key={l}
              className={lang === l ? "on" : ""}
              onClick={() => patch({ language: l })}
            >
              {l === "zh" ? "中文" : "English"}
            </button>
          ))}
        </div>
      </section>

      <section className="card">
        <h2>{t("model", lang)}</h2>
        <p className="note">
          {t("api_key_current", lang)}：{state.provider_label} · {state.model}
          {state.has_key ? "" : `（${t("api_key_none", lang)}）`}
        </p>
        <div className="row">
          <input
            value={modelInput}
            onChange={(e) => setModelInput(e.target.value)}
            aria-label={t("model", lang)}
          />
          <button onClick={() => patch({ model: modelInput })}>
            {t("confirm", lang)}
          </button>
        </div>
        <p className="note">{t("model_note", lang)}</p>
        <h2>{t("think", lang)}</h2>
        <div className="seg">
          {(["off", "low", "medium", "high"] as const).map((lv) => (
            <button
              key={lv}
              className={state.think_level === lv ? "on" : ""}
              onClick={() => patch({ think_level: lv })}
            >
              {lv}
            </button>
          ))}
        </div>
      </section>

      <section className="card">
        <h2>{t("permission", lang)}</h2>
        <p className="note">{t("sandbox", lang)}</p>
        <div className="seg">
          {(["readonly", "workspace", "unrestricted"] as const).map((mode) => (
            <button
              key={mode}
              className={state.sandbox_mode === mode ? "on" : ""}
              onClick={() => patch({ sandbox_mode: mode })}
            >
              {t(`sandbox_${mode}`, lang)}
            </button>
          ))}
        </div>
        <p className="note">{t("sandbox_desc", lang)}</p>
        <p className="note">{t("approval_axis", lang)}</p>
        <div className="seg">
          {(["always", "on_escalation", "never"] as const).map((mode) => (
            <button
              key={mode}
              className={state.approval_policy === mode ? "on" : ""}
              onClick={() => patch({ approval_policy: mode })}
            >
              {t(`approval_${mode}`, lang)}
            </button>
          ))}
        </div>
        <p className="note">{t("approval_desc", lang)}</p>
        <p className="note">{t("approval_cache", lang)}</p>
        {(state.approval_cache ?? []).length === 0 ? (
          <p className="note">{t("approval_cache_empty", lang)}</p>
        ) : (
          <>
            {(state.approval_cache ?? []).map((key) => (
              <div className="row" key={key}>
                <span className="note">{key}</span>
                <button
                  onClick={() => patch({ approval_cache_revoke: key })}
                >
                  {t("approval_cache_revoke", lang)}
                </button>
              </div>
            ))}
            <button onClick={() => patch({ approval_cache_clear: true })}>
              {t("approval_cache_clear", lang)}
            </button>
          </>
        )}
        <p className="note">{t("hard_allowlist", lang)}</p>
        <p className="note">{t("hard_allowlist_desc", lang)}</p>
        {(state.hard_allowlist ?? []).length === 0 ? (
          <p className="note">{t("hard_allowlist_empty", lang)}</p>
        ) : (
          (state.hard_allowlist ?? []).map((entry) => (
            <div className="row" key={entry}>
              <span className="note">{entry}</span>
              <button
                onClick={() => patch({ hard_allowlist_remove: entry })}
              >
                {t("hard_allowlist_remove", lang)}
              </button>
            </div>
          ))
        )}
        <div className="row">
          <input
            value={allowInput}
            onChange={(e) => setAllowInput(e.target.value)}
            placeholder={t("hard_allowlist_hint", lang)}
            aria-label={t("hard_allowlist", lang)}
          />
          <button
            onClick={async () => {
              if (!allowInput.trim()) return;
              try {
                await patch({ hard_allowlist_add: allowInput.trim() });
                setAllowInput("");
                setAllowMsg("");
              } catch (err) {
                setAllowMsg(err instanceof Error ? err.message : String(err));
              }
            }}
          >
            {t("hard_allowlist_add", lang)}
          </button>
        </div>
        {allowMsg && <p className="note">{allowMsg}</p>}
      </section>

      <section className="card">
        <h2>{t("tts", lang)}</h2>
        <p className="note">{t("tts_note", lang)}</p>
        <p className="note">
          {lang === "en"
            ? "Data flow: speech recognition runs on this PC; transcribed text and takeover screenshots go to your configured model provider; online TTS sends reply text to Microsoft Edge speech service. Offline Matcha/system voices stay local."
            : "数据去向：语音识别在本机；转写文本与接管截图发给你配置的模型服务商；联网语音合成把回复文本发给微软 Edge 语音服务，离线 Matcha/系统语音不出本机。"}
        </p>
        <div className="seg">
          {(["edge", "matcha", "sapi"] as const).map((e) => (
            <button
              key={e}
              className={state.tts_engine === e ? "on" : ""}
              onClick={() => patch({ tts_engine: e })}
            >
              {t(`tts_${e}`, lang)}
            </button>
          ))}
        </div>
        {state.tts_engine === "edge" && (
          <div className="row">
            <select
              value={state.tts_voice}
              aria-label={t("tts_voice", lang)}
              onChange={(ev) => patch({ tts_voice: ev.target.value })}
            >
              {EDGE_VOICES.map(([id, label]) => (
                <option key={id} value={id}>
                  {label}
                </option>
              ))}
            </select>
            <button
              onClick={() =>
                preview({ tts_engine: "edge", tts_voice: state.tts_voice })
              }
            >
              {t("tts_preview", lang)}
            </button>
          </div>
        )}
        {state.tts_engine === "matcha" && (
          <>
            <div className="row">
              <select
                value={state.tts_offline_voice}
                aria-label={t("tts_voice", lang)}
                onChange={(ev) =>
                  patch({ tts_offline_voice: ev.target.value })
                }
              >
                <option value="standard">标准音色</option>
                <option value="deep">低沉音色</option>
                <option value="bright">明亮音色</option>
              </select>
              <button
                onClick={() =>
                  preview({
                    tts_engine: "matcha",
                    tts_offline_voice: state.tts_offline_voice,
                  })
                }
              >
                {t("tts_preview", lang)}
              </button>
            </div>
            <p className="note">{t("tts_offline_note", lang)}</p>
          </>
        )}
        {state.tts_engine === "sapi" && (
          <>
            <div className="row">
              <button onClick={() => preview({ tts_engine: "sapi" })}>
                {t("tts_preview", lang)}
              </button>
            </div>
            <p className="note">{t("tts_sapi_note", lang)}</p>
          </>
        )}
        {ttsMsg && <p className="note">{ttsMsg}</p>}
      </section>

      <section className="card">
        <h2>{t("api_key", lang)}</h2>
        <p className="note">{t("api_key_note", lang)}</p>
        <div className="row">
          <input
            type="password"
            value={keyInput}
            placeholder={t("api_key_hint", lang)}
            onChange={(e) => setKeyInput(e.target.value)}
          />
          <select value={provider} onChange={(e) => setProvider(e.target.value)}>
            <option value="">{t("auto_detect", lang)}</option>
            {[
              ["gemini", "Gemini（谷歌）"],
              ["deepseek", "DeepSeek"],
              ["agnes-cn", "Agnes（中国站）"],
              ["agnes-intl", "Agnes（国际站）"],
              ["zhipu", "智谱 GLM"],
              ["kimi", "Kimi（月之暗面）"],
              ["qwen", "通义千问"],
              ["openai", "OpenAI"],
              ["anthropic", "Anthropic Claude"],
            ].map(([id, label]) => (
              <option key={id} value={id}>
                {label}
              </option>
            ))}
          </select>
          <button className="primary" onClick={switchKey} disabled={verifying}>
            {verifying ? t("verifying", lang) : t("confirm_switch", lang)}
          </button>
        </div>
        {keyMsg && <p className="note">{keyMsg}</p>}
        <p className="note">
          {lang === "en"
            ? "Adapted models (verified or officially confirmed; others are not specially adapted):"
            : "已适配模型（实测或官方确认；未列出的未做专门适配，切换可能被拒）："}
        </p>
        {[
          ["智谱 GLM", "glm-4v-flash", "识图✓ 工具✓", "免费"],
          ["Gemini（谷歌）", "gemini-3.5-flash-lite", "识图✓ 工具✓", "免费档约500次/日"],
          ["Agnes（中国站）", "agnes-3.0-flash", "识图✓ 工具✓", "免费"],
          ["Agnes（国际站）", "agnes-3.0-flash", "识图✓ 工具✓", "免费"],
          ["Kimi（月之暗面）", "kimi-k2.6", "识图✓ 工具✓", "付费，新用户有代金券"],
          ["通义千问", "qwen3.7-plus", "识图✓ 工具✓", "新用户免费额度，之后付费"],
          ["DeepSeek", "deepseek-flash", "识图✗ 工具✓（接管看屏失效）", "付费"],
        ].map(([prov, model, cap, price]) => (
          <p className="note" key={`${prov}-${model}`}>
            {prov} · {model} · {cap} · {price}
          </p>
        ))}
      </section>

      <section className="card">
        <button
          className="cand-toggle"
          onClick={() => setCandsOpen((v) => !v)}
          aria-expanded={candsOpen}
        >
          <span>
            {t(candsOpen ? "candidates_close" : "candidates_open", lang)}（
            {cands.length}）
          </span>
          <span>{candsOpen ? "▾" : "▸"}</span>
        </button>
        {candsOpen && (
          <>
            <div className="seg cand-tabs">
              {(
                [
                  ["全部", "cat_all"],
                  ["工作类", "cat_work"],
                  ["游戏类", "cat_game"],
                  ["用户兴趣类", "cat_interest"],
                  ["日常类", "cat_daily"],
                  ["其他", "cat_other"],
                ] as const
              ).map(([cat, key]) => {
                const n =
                  cat === "全部"
                    ? cands.length
                    : cands.filter(
                        (c) => (c.category || "其他") === cat,
                      ).length;
                return (
                  <button
                    key={cat}
                    className={candCat === cat ? "on" : ""}
                    onClick={() => setCandCat(cat)}
                  >
                    {t(key, lang)}（{n}）
                  </button>
                );
              })}
            </div>
            <p className="note">{t("candidates_note", lang)}</p>
            {cands.filter(
              (c) => candCat === "全部" || (c.category || "其他") === candCat,
            ).length === 0 && (
              <p className="note">{t("candidates_empty", lang)}</p>
            )}
            {cands
              .filter(
                (c) =>
                  candCat === "全部" || (c.category || "其他") === candCat,
              )
              .map((c) => (
                <div key={c.id} className="cand">
                  <p>{c.text}</p>
                  <p className="note">
                    {c.category || "其他"} · {c.ts} · {c.source} → {c.target}
                  </p>
                  <div className="row">
                    <button onClick={() => decideCand(c.id, false)}>
                      {t("discard", lang)}
                    </button>
                    <button
                      className="primary"
                      onClick={() => decideCand(c.id, true)}
                    >
                      {t("confirm", lang)}
                    </button>
                  </div>
                </div>
              ))}
          </>
        )}
      </section>

      <section className="card">
        <h2>{t("privacy", lang)}</h2>
        <label className="switch-row">
          <span>{t("running_apps", lang)}</span>
          <input
            type="checkbox"
            checked={state.running_apps_enabled}
            onChange={(e) => patch({ running_apps_enabled: e.target.checked })}
          />
        </label>
        <p className="note">{t("running_apps_note", lang)}</p>
        <label className="switch-row">
          <span>{t("desktop_awareness", lang)}</span>
          <input
            type="checkbox"
            disabled={!state.running_apps_enabled}
            checked={state.running_apps_enabled && state.desktop_awareness_enabled}
            onChange={(e) => patch({ desktop_awareness_enabled: e.target.checked })}
          />
        </label>
        <p className="note">{t("desktop_awareness_note", lang)}</p>
        <label className="switch-row">
          <span>{t("record_activity", lang)}</span>
          <input
            type="checkbox"
            checked={state.activity_collection_enabled}
            onChange={(e) =>
              patch({ activity_collection_enabled: e.target.checked })
            }
          />
        </label>
        <p className="note">{state.retention_text}</p>
        <button
          onClick={async () => {
            const r = await api.deleteActivity();
            setKeyMsg(t("deleted", lang).replace("%d", String(r.removed)));
          }}
        >
          {t("delete_activity", lang)}
        </button>
      </section>

      <section className="card">
        <h2>{t("autostart", lang)}</h2>
        <label className="switch-row">
          <span>{t("autostart_sw", lang)}</span>
          <input
            type="checkbox"
            checked={autostart === true}
            disabled={autostart === null}
            onChange={async (e) => {
              const want = e.target.checked;
              try {
                setAutostart(await autostartSet(want));
              } catch {
                setAutostart(!want);
              }
            }}
          />
        </label>
        <p className="note">{t("autostart_note", lang)}</p>
      </section>

      <button className="quit" onClick={quitApp}>
        {t("quit", lang)}
      </button>
    </div>
  );
}

/* ---------------------------------------------------------- 语音圆形窗
   纯黑圆、无文字、隐形拖动手柄+X（鼠标靠近才显示）；退出：点 X 或
   Win+` / Ctrl+Alt+V 状态机（全局快捷键由 Tauri 壳注册）。 */
function VoiceWindow() {
  const { state } = useCoreState();
  const [orbState, setOrbState] = useState("listening");
  useEvents((e) => {
    if (e.type === "voice_state") setOrbState(String(e.state ?? "idle"));
  }, state !== null);

  const exit = async () => {
    // 先关窗再停语音：voiceStop 慢/挂时不挡退出
    void api.voiceStop().catch(() => {});
    await hideSelf();
    await showWindow("main");
  };

  return (
    <div className="voice-circle">
      <Orb state={orbState === "off" ? "idle" : orbState} black />
      <div className="voice-controls">
        <button
          className="voice-btn voice-drag"
          aria-label="drag"
          title="drag"
          onMouseDown={(e) => {
            e.preventDefault();
            void startDragSelf();
          }}
        >
          <svg width="14" height="18" viewBox="0 0 14 18" aria-hidden="true">
            {[3, 9, 15].map((cy) =>
              [4, 10].map((cx) => (
                <circle key={`${cx}-${cy}`} cx={cx} cy={cy} r="1.7" fill="currentColor" />
              )),
            )}
          </svg>
        </button>
        <button className="voice-btn voice-x" onClick={exit} aria-label="exit">
          ×
        </button>
      </div>
    </div>
  );
}


/* ---------------------------------------------------------- 审批请求窗
   独立悬浮窗：面板收起/语音圆窗状态下有待审批（如调整系统音量）
   时由 Rust 壳唤出；同意才执行，拒绝/超时不动。 */
function ApprovalWindow() {
  const { state } = useCoreState();
  const lang: Lang = state?.language ?? "zh";
  const [approval, setApproval] = useState<Approval | null>(null);
  useEffect(() => {
    let alive = true;
    const tick = async () => {
      const pending = await api.gatePending().catch(() => []);
      if (!alive) return;
      setApproval(
        pending.length > 0
          ? { id: pending[0].id, title: pending[0].title, detail: pending[0].detail, cacheable: pending[0].cacheable, voice_once: pending[0].voice_once, task_scope: pending[0].task_scope }
          : null,
      );
    };
    const timer = setInterval(tick, 500);
    tick();
    return () => {
      alive = false;
      clearInterval(timer);
    };
  }, []);
  const decide = async (approved: boolean, remember = false, taskOnly = false) => {
    if (!approval) return;
    const id = approval.id;
    setApproval(null);
    await api.approve(id, approved, remember, taskOnly).catch(() => {});
    // The backend hides the window once the whole queue is empty.
    // Hiding here would flash it off and on between adjacent requests.
  };
  return (
    <div className="approval-window" data-tauri-drag-region>
      {approval ? (
        <>
          <h3>{t("approve_title", lang)}{approval.voice_once && <small style={{fontSize:13, marginLeft:12, color:"#a8dccc"}}>说“允许这次”或“拒绝这次”</small>}</h3>
          <p className="approval-title">{approval.title}</p>
          <pre>{approval.detail}</pre>
          {approval.task_scope && (
            <div className="approval-scope">
              {lang === "en" ? "For this task" : "仅限当前任务"} · {approval.task_scope}
            </div>
          )}
          <div className="approval-actions">
            <button onClick={() => decide(false)}>{t("approve_no", lang)}</button>
            {approval.cacheable && (
              <button onClick={() => decide(true, true)}>
                {t("approve_remember", lang)}
              </button>
            )}
            <button className={approval.task_scope ? "" : "primary"} onClick={() => decide(true)}>
              {approval.task_scope ? (lang === "en" ? "Once" : "仅这次") : t("approve_yes", lang)}
            </button>
            {approval.task_scope && (
              <button className="primary" onClick={() => decide(true, false, true)}>
                {lang === "en" ? "Allow for task" : "本任务允许"}
              </button>
            )}
          </div>
        </>
      ) : (
        <p className="note">{t("approve_none", lang)}</p>
      )}
    </div>
  );
}

/** 渲染崩溃兜底：给重载入口，永不整窗空白（2026-12-15 面板空白教训）。 */
class ErrorBoundary extends Component<
  { children: ReactNode },
  { error: string }
> {
  state = { error: "" };
  static getDerivedStateFromError(e: unknown) {
    return { error: e instanceof Error ? e.message : String(e) };
  }
  render() {
    if (this.state.error) {
      return (
        <div className="panel" style={{ padding: 20, gap: 12 }}>
          <div>界面出错了：{this.state.error}</div>
          <button className="primary" onClick={() => location.reload()}>
            重新加载
          </button>
        </div>
      );
    }
    return this.props.children;
  }
}

export default function App() {
  const [route, setRoute] = useState(location.hash);
  useEffect(() => {
    const onHash = () => setRoute(location.hash);
    addEventListener("hashchange", onHash);
    return () => removeEventListener("hashchange", onHash);
  }, []);
  const page = route.startsWith("#/settings") ? (
    <Settings />
  ) : route.startsWith("#/approval") ? (
    <ApprovalWindow />
  ) : route.startsWith("#/voice") ? (
    <VoiceWindow />
  ) : (
    <Panel />
  );
  return <ErrorBoundary>{page}</ErrorBoundary>;
}
