import { useState } from "react";
import type { Lang } from "./i18n";

type Step = { tool: string; target: string; state: string };
export type Progress = { phase: string; elapsed: number; steps: Step[] };
type Labels = Record<string, [string, string]>;

const actions: Labels = {
  get_activity: ["查看本机活动", "Check activity"],
  list_dir: ["查看文件夹", "List folder"],
  read_file: ["读取文件", "Read file"],
  search_code: ["搜索文件内容", "Search file contents"],
  search_files: ["查找文件", "Find files"],
  update_plan: ["更新计划", "Update plan"],
  read_memory: ["查阅记忆", "Read memory"],
  append_memory: ["提交记忆候选", "Suggest memory"],
  web_search: ["搜索网页", "Search the web"],
  web_fetch: ["读取网页", "Read page"],
  run_command: ["执行本机命令", "Run command"],
  write_file: ["写入文件", "Write file"],
  apply_patch: ["修改文件", "Edit file"],
  mcp_list_tools: ["查找可用工具", "Find tools"],
  mcp_call: ["使用外部工具", "Use external tool"],
  look_at_screen: ["查看屏幕", "Check screen"],
  take_over_computer: ["操作电脑", "Control computer"],
  act_on_control: ["操作界面", "Interact with window"],
  inspect_desktop: ["检查桌面", "Inspect desktop"],
  list_running_apps: ["检查运行中的应用", "Check running apps"],
  list_apps: ["查询本机清单", "Search local inventory"],
  open_app: ["打开应用", "Open app"],
  play_music: ["播放音乐", "Play music"],
};
const phases: Labels = {
  sending: ["正在发送", "Sending"],
  queued: ["正在排队", "Queued"],
  preparing: ["正在准备", "Preparing"],
  thinking: ["正在思考", "Thinking"],
  review: ["正在检查结果", "Reviewing results"],
  desktop: ["正在操作桌面", "Working on desktop"],
  tool: ["正在执行", "Working"],
  waiting: ["等待请求额度恢复", "Waiting for quota"],
  retry: ["正在重试", "Retrying"],
  approval: ["等待你确认权限", "Waiting for approval"],
  stopped: ["已停止", "Stopped"],
  error: ["任务中断", "Interrupted"],
  done: ["执行过程", "Activity"],
};
const outcomes: Labels = {
  ok: ["完成", "Done"], failed: ["未通过", "Failed"], skipped: ["已跳过", "Skipped"],
  stopped: ["已停止", "Stopped"], incomplete: ["未完成", "Incomplete"], running: ["进行中", "Running"],
};

export function TaskProgress({ data, lang, live=false, status="" }: {
  data: Progress; lang: Lang; live?: boolean; status?: string;
}) {
  const [expanded, setExpanded] = useState(false);
  const { steps, elapsed, phase } = data;
  const en = lang === "en";
  const label = (table: Labels, id: string) => table[id]?.[en ? 1 : 0] ?? (en ? "Working" : "执行操作");
  const count = steps.length;
  if (!live && !count) return null;
  const interactive = live ? count > 3 : count > 0;
  const visible = expanded ? steps : live ? steps.slice(-3) : [];
  const issues = steps.filter(s => s.state === "failed" || s.state === "skipped").length;
  const time = elapsed < 60 ? elapsed + (en ? "s" : " 秒") :
    Math.floor(elapsed/60) + ":" + String(elapsed%60).padStart(2,"0");
  const head = <>
    {live && <span className="task-pulse" aria-hidden="true" />}
    <strong aria-live="polite">{status || label(phases, phase)}</strong>
    {!!count && <span>{en ? count + (count===1 ? " step" : " steps") : count + " 步"}</span>}
    {!live && !!issues && <span className="task-warn">{en ? issues+" issues" : issues+" 步未通过"}</span>}
    <time>{time}</time>
    {interactive && <span aria-hidden="true">{expanded ? "▴" : "▾"}</span>}
  </>;
  return <section className={`task-log acrylic ${live ? "live" : ""} ${phase}`}>
    {interactive ? <button className="task-head" aria-expanded={expanded}
      onClick={()=>setExpanded(v=>!v)}>{head}</button> : <div className="task-head">{head}</div>}
    {!!visible.length && <ol>
      {visible.map((s, i) => {
        const n = count-visible.length+i+1;
        const title = label(actions,s.tool) + (s.target ? " · "+s.target : "");
        return <li key={n} className={s.state}>
          <span className="task-no">{String(n).padStart(2,"0")}</span>
          <span className="task-label" title={title}>{title}</span>
          <span className="task-outcome">{phase==="approval" && s.state==="running" ?
            (en ? "Waiting" : "待确认") : label(outcomes,s.state)}</span>
        </li>;
      })}
    </ol>}
  </section>;
}
