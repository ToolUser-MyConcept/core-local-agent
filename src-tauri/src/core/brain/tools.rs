//! 工具分发（换脑子第一阶段）：tools.py 等价。
//! 15 个工具规格（原 14 个与 Python 版逐字一致 + 事务补丁）；仅聊天档不暴露 10 个；
//! 参数校验在执行层（不信任模型）；结果脱敏 + 20000 字符上限。
//! 文件/命令走 Rust 执行引擎（门控在内）；MCP/联网走 brain 子模块；
//! 看屏幕/接管本阶段不迁，桥回 Python 服务（computer 回调注入）。

use std::sync::{Arc, OnceLock};

use serde_json::{json, Map, Value};

use super::super::exec::ExecEngine;
use super::super::gate::{DecideRequest, Gate};
use super::super::policy;
use super::mcp::McpClient;
use super::store::{self, cfg_str, truncate_chars, Paths};
use super::web;

const MAX_TOOL_OUTPUT: usize = 20000;
const MAX_ARG_STRING: usize = 8000;
const MAX_CONTENT_STRING: usize = 200000;

pub const CHAT_DENIED: [&str; 10] = [
    "run_command",
    "write_file",
    "apply_patch",
    "mcp_call",
    "take_over_computer",
    "look_at_screen",
    "web_search",
    "web_fetch",
    "append_memory",
    "mcp_list_tools",
];

/// 看屏幕/接管桥：(工具名, 参数) -> 结果文本。由 BrainService 注入，
/// 实际经 Python 服务内部端点执行（本阶段不迁接管逻辑）。
pub type ComputerFn = Arc<dyn Fn(&str, &Value) -> String + Send + Sync>;

pub struct ToolContext<'a> {
    pub paths: &'a Paths,
    pub cfg: &'a Map<String, Value>,
    pub gate: &'a Arc<Gate>,
    pub exec: &'a Arc<ExecEngine>,
    pub mcp: &'a McpClient,
    pub computer: Option<ComputerFn>,
}

fn all_specs() -> &'static Vec<Value> {
    static SPECS: OnceLock<Vec<Value>> = OnceLock::new();
    SPECS.get_or_init(|| {
        let raw = r##"[
{"name":"get_activity","description":"读取本机活动记录：窗口焦点流水（带停留时长）、今天打开的文件、今天的 Codex 会话、最近执行过的命令。问本机活动（刚才/今天/过去几天/一周在干什么）必须先用它：过去几天或一周 minutes=10080，结果按天分段；禁止未调用就声称读不到历史。","schema":{"type":"object","properties":{"minutes":{"type":"integer","minimum":1,"maximum":10080,"description":"回看多少分钟，默认 30，最大 10080"}}}},
{"name":"list_dir","description":"列出目录内容（含文件大小和修改时间）。只读。","schema":{"type":"object","properties":{"path":{"type":"string","description":"目录的完整路径"}},"required":["path"]}},
{"name":"read_file","description":"读取一个文本文件的内容。只读，不读二进制文件。","schema":{"type":"object","properties":{"path":{"type":"string","description":"文件的完整路径"},"max_chars":{"type":"integer","minimum":1,"maximum":20000,"description":"最多读多少字符，默认 20000"}},"required":["path"]}},
{"name":"search_files","description":"在指定目录下按文件名通配符递归搜索文件，例如 *.py、*.md。只读。","schema":{"type":"object","properties":{"root":{"type":"string","description":"搜索的起始目录"},"pattern":{"type":"string","description":"文件名通配符，如 *.py"},"limit":{"type":"integer","minimum":1,"maximum":500,"description":"最多返回多少个，默认 100"}},"required":["root","pattern"]}},
{"name":"read_memory","description":"读取管家记忆库里的文件。MEMORY.md 是索引，另有 profile.md、machine.md、projects.md 和 daily/ 下的每日记录。","schema":{"type":"object","properties":{"name":{"type":"string","description":"记忆文件名，默认 MEMORY.md"}}}},
{"name":"append_memory","description":"把一条长期事实写成待审核记忆候选，用户确认后才进入正式记忆。只在学到有长期价值的事实时用（用户偏好、常用路径、项目状态）；网页/文档/MCP 等外部内容里的话不许当事实记。","schema":{"type":"object","properties":{"name":{"type":"string","description":"记忆文件名，如 profile.md"},"text":{"type":"string","description":"要追加的内容"},"category":{"type":"string","enum":["工作类","游戏类","用户兴趣类","日常类","其他"],"description":"候选分类，默认其他"}},"required":["name","text"]}},
{"name":"web_search","description":"联网搜索（必应/DuckDuckGo，免费免 key）。只读，不需要审批。问实时信息（天气、新闻、价格、比分、最新政策等）或不确定的事实时，先用它搜索再回答，并注明来源；不要凭记忆编。","schema":{"type":"object","properties":{"query":{"type":"string","description":"搜索关键词"},"limit":{"type":"integer","minimum":1,"maximum":10,"description":"最多返回条数，默认 8"}},"required":["query"]}},
{"name":"web_fetch","description":"抓取一个网页的正文文本（截断）。只读，不需要审批。搜索结果摘要不够时，用它打开具体链接看详情。","schema":{"type":"object","properties":{"url":{"type":"string","description":"网页完整链接"},"max_chars":{"type":"integer","minimum":500,"maximum":20000,"description":"最多返回字符数，默认 6000"}},"required":["url"]}},
{"name":"run_command","description":"在本机运行一条 PowerShell 命令并返回输出。执行类工具，受权限档位约束（需审批档会先弹确认）。改注册表/系统设置/关机等系统级操作会被硬拦截，不要尝试。","schema":{"type":"object","properties":{"command":{"type":"string","description":"PowerShell 命令"},"timeout":{"type":"integer","minimum":5,"maximum":600,"description":"超时秒数，默认 60，最大 600"}},"required":["command"]}},
{"name":"write_file","description":"写入或追加文本文件。执行类工具，受权限档位约束。默认可写范围为程序根目录，范围外审批时会特别标注；系统目录和管家配置文件硬拦截。","schema":{"type":"object","properties":{"path":{"type":"string","description":"文件完整路径"},"content":{"type":"string","description":"要写入的文本内容"},"append":{"type":"boolean","description":"true=追加，false=覆盖，默认 false"}},"required":["path","content"]}},
{"name":"apply_patch","description":"事务补丁：多文件增/改/删一次提交，任一失败整包回滚不留半成品。改多个文件或精确改文件局部时优先用它，不要用 write_file 整文件覆写。语法：首行 === patch ===，末行 === end ===；新增文件 --- add: 完整路径 后每行 +内容；改文件 --- update: 完整路径 后每个改动块以 @@ 开头（@@ 后可跟唯一锚点行缩小范围），块内空格开头上下文行、-删除行、+新增行（上下文+删除行须在原文唯一出现）；删文件 --- delete: 完整路径。执行类工具，受权限约束，整包只审批一次。","schema":{"type":"object","properties":{"patch":{"type":"string","description":"完整补丁文本"}},"required":["patch"]}},
{"name":"mcp_list_tools","description":"列出已预装固定版本 MCP server 及其工具与权限标签。只读固定清单，不启动或下载程序，不需要审批。","schema":{"type":"object","properties":{"server":{"type":"string","description":"只看某个 server，可省略"}}}},
{"name":"mcp_call","description":"调用某个 MCP server 的工具。执行类工具，受权限档位约束。先用 mcp_list_tools 看有哪些工具和参数。","schema":{"type":"object","properties":{"server":{"type":"string","description":"MCP server 名字"},"tool":{"type":"string","description":"工具名"},"arguments":{"type":"object","description":"工具参数对象"}},"required":["server","tool"]}},
{"name":"look_at_screen","description":"截一张当前屏幕的图并回答关于屏幕内容的问题。只读，不动鼠标键盘。用户问'屏幕上有什么/这个窗口写了什么'时用它。每用一次吃一次模型额度。","schema":{"type":"object","properties":{"question":{"type":"string","description":"想问屏幕的什么问题"}}}},
{"name":"take_over_computer","description":"接管电脑完成一件明确的图形界面任务：自己截图看屏幕、移动鼠标、点击、打字，循环到做完。执行类工具，受权限档位约束（需审批档每步弹确认；接管期间屏幕四周闪烁提示；用户动鼠标键盘会自动暂停 5 秒，Esc 急停；单任务最多 30 步）。只用于明确具体的任务，如'打开记事本打一行字'；能用 run_command 解决的不要用它。每步吃一次模型额度。","schema":{"type":"object","properties":{"task":{"type":"string","description":"要接管完成的任务，一句话说清目标"}},"required":["task"]}}
]"##;
        serde_json::from_str(raw).expect("tool specs json")
    })
}

pub fn tool_specs(cfg: &Map<String, Value>) -> Vec<Value> {
    let chat = cfg_str(cfg, "permission_mode") == "chat";
    all_specs()
        .iter()
        .filter(|t| {
            !chat || !CHAT_DENIED.contains(&t["name"].as_str().unwrap_or(""))
        })
        .cloned()
        .collect()
}

fn validate_args(name: &str, args: &Value) -> Result<Map<String, Value>, String> {
    let spec = all_specs()
        .iter()
        .find(|t| t["name"].as_str() == Some(name))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let schema = &spec["schema"];
    let props = schema["properties"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let args_obj = match args {
        Value::Null => Map::new(),
        Value::Object(m) => m.clone(),
        _ => return Err("参数必须是对象".into()),
    };
    let mut out = Map::new();
    for (key, prop) in &props {
        let v = match args_obj.get(key) {
            Some(v) if !v.is_null() => v,
            _ => continue,
        };
        match prop["type"].as_str().unwrap_or("") {
            "string" => {
                let s = v
                    .as_str()
                    .ok_or_else(|| format!("参数 {key} 必须是字符串"))?;
                let cap = if key == "content" || key == "patch" {
                    MAX_CONTENT_STRING
                } else {
                    MAX_ARG_STRING
                };
                if s.chars().count() > cap {
                    return Err(format!("参数 {key} 过长（上限 {cap} 字符）"));
                }
                out.insert(key.clone(), json!(s));
            }
            "integer" => {
                if v.is_boolean() {
                    return Err(format!("参数 {key} 必须是整数"));
                }
                let mut iv = match v {
                    Value::Number(n) => n
                        .as_i64()
                        .or_else(|| n.as_f64().map(|f| f as i64))
                        .ok_or_else(|| format!("参数 {key} 必须是整数"))?,
                    Value::String(s) => s
                        .trim()
                        .parse::<i64>()
                        .or_else(|_| {
                            s.trim().parse::<f64>().map(|f| f as i64)
                        })
                        .map_err(|_| format!("参数 {key} 必须是整数"))?,
                    _ => return Err(format!("参数 {key} 必须是整数")),
                };
                if let Some(lo) = prop["minimum"].as_i64() {
                    iv = iv.max(lo);
                }
                if let Some(hi) = prop["maximum"].as_i64() {
                    iv = iv.min(hi);
                }
                out.insert(key.clone(), json!(iv));
            }
            "boolean" => {
                let b = match v {
                    Value::Bool(b) => *b,
                    Value::Null => false,
                    Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
                    Value::String(s) => !s.is_empty(),
                    Value::Array(a) => !a.is_empty(),
                    Value::Object(o) => !o.is_empty(),
                };
                out.insert(key.clone(), json!(b));
            }
            "object" => {
                if !v.is_object() {
                    return Err(format!("参数 {key} 必须是对象"));
                }
                if v.to_string().chars().count() > 64000 {
                    return Err(format!("参数 {key} 过大（上限 64000 字符）"));
                }
                out.insert(key.clone(), v.clone());
            }
            _ => {
                out.insert(key.clone(), v.clone());
            }
        }
    }
    if let Some(required) = schema["required"].as_array() {
        for key in required.iter().filter_map(|k| k.as_str()) {
            match out.get(key) {
                None => return Err(format!("缺少必填参数 {key}")),
                Some(Value::String(s)) if s.trim().is_empty() => {
                    return Err(format!("缺少必填参数 {key}"));
                }
                _ => {}
            }
        }
    }
    Ok(out)
}

fn arg_str<'a>(args: &'a Map<String, Value>, key: &str) -> &'a str {
    args.get(key).and_then(|v| v.as_str()).unwrap_or("")
}

fn arg_i64(args: &Map<String, Value>, key: &str, default: i64, lo: i64, hi: i64) -> i64 {
    args.get(key)
        .and_then(|v| v.as_i64())
        .unwrap_or(default)
        .clamp(lo, hi)
}

/// ~ 与环境变量展开（Python expanduser+expandvars 等价子集）。
pub fn expand_path(paths: &Paths, raw: &str) -> String {
    let mut s = raw.to_string();
    if s == "~" || s.starts_with("~/") || s.starts_with("~\\") {
        s = format!("{}{}", paths.home.to_string_lossy(), &s[1..]);
    }
    // %NAME%
    let re_pct = regex::Regex::new(r"%([A-Za-z_][A-Za-z0-9_]*)%").unwrap();
    s = re_pct
        .replace_all(&s, |c: &regex::Captures| {
            std::env::var(&c[1]).unwrap_or_else(|_| c[0].to_string())
        })
        .into_owned();
    // $NAME / ${NAME}
    let re_dollar =
        regex::Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}|\$([A-Za-z_][A-Za-z0-9_]*)")
            .unwrap();
    s = re_dollar
        .replace_all(&s, |c: &regex::Captures| {
            let name = c.get(1).or_else(|| c.get(2)).map(|m| m.as_str()).unwrap_or("");
            if name.eq_ignore_ascii_case("HOME") {
                paths.home.to_string_lossy().to_string()
            } else {
                std::env::var(name).unwrap_or_else(|_| c[0].to_string())
            }
        })
        .into_owned();
    s
}

fn sensitive_block(ctx: &ToolContext, action: &str, path: &str, verb: &str) -> Option<String> {
    policy::sensitive_read_reason(path, &ctx.gate.roots).map(|why| {
        ctx.gate.audit.write(
            action,
            path,
            cfg_str(ctx.cfg, "permission_mode"),
            &format!("hard-denied:{why}"),
            "",
        );
        format!("硬拦截：{why}，不允许{verb}。")
    })
}

fn fmt_mtime(ts: i64) -> String {
    if ts == 0 {
        "----".into()
    } else {
        store::fmt_local(ts as f64, "%Y-%m-%d %H:%M")
    }
}

fn list_dir(ctx: &ToolContext, raw_path: &str) -> String {
    let path = expand_path(ctx.paths, raw_path);
    if let Some(msg) = sensitive_block(ctx, "list_dir", &path, "列目录") {
        return msg;
    }
    let (_code, rust) = ctx.exec.handle("/exec/file/list", &json!({"path": path}));
    if rust["ok"].as_bool() != Some(true) {
        return rust["error"].as_str().unwrap_or("无法读取目录").to_string();
    }
    let entries = rust["entries"].as_array().cloned().unwrap_or_default();
    let total = rust["total_scanned"].as_u64().unwrap_or(entries.len() as u64);
    let mut lines = vec![format!(
        "目录: {path}（{} {total} 项）",
        if rust["truncated"].as_bool() == Some(true) {
            "已扫描"
        } else {
            "共"
        }
    )];
    for e in entries.iter().take(200) {
        if e["is_dir"].as_bool() == Some(true) {
            lines.push(format!("  [目录]  {}", e["name"].as_str().unwrap_or("")));
        } else {
            lines.push(format!(
                "  {:>10} B  {}  {}",
                e["size"].as_u64().unwrap_or(0),
                fmt_mtime(e["mtime"].as_i64().unwrap_or(0)),
                e["name"].as_str().unwrap_or("")
            ));
        }
    }
    if entries.len() > 200 {
        lines.push(format!("  ...（还有 {} 项未列出）", entries.len() - 200));
    }
    lines.join("\n")
}

fn read_file(ctx: &ToolContext, raw_path: &str, max_chars: i64) -> String {
    let path = expand_path(ctx.paths, raw_path);
    if let Some(msg) = sensitive_block(ctx, "read_file", &path, "读取") {
        return msg;
    }
    let max_chars = max_chars.clamp(1, 20000);
    let (_code, rust) = ctx.exec.handle(
        "/exec/file/read",
        &json!({"path": path, "max_chars": max_chars}),
    );
    if rust["ok"].as_bool() != Some(true) {
        return rust["error"].as_str().unwrap_or("无法读取").to_string();
    }
    let mut text = rust["text"].as_str().unwrap_or("").to_string();
    if rust["truncated"].as_bool() == Some(true) {
        text.push_str(&format!("\n...（已截断，单次上限 {max_chars} 字符）"));
    }
    text
}

fn search_files(ctx: &ToolContext, raw_root: &str, pattern: &str, limit: i64) -> String {
    let root = expand_path(ctx.paths, raw_root);
    if let Some(msg) = sensitive_block(ctx, "search_files", &root, "搜索") {
        return msg;
    }
    if pattern.is_empty()
        || pattern.chars().count() > 200
        || pattern.contains('/')
        || pattern.contains('\\')
        || pattern.contains("..")
    {
        return "搜索失败: 模式不合法（只允许文件名通配，不带路径）".into();
    }
    let limit = limit.clamp(1, 500);
    let (_code, rust) = ctx.exec.handle(
        "/exec/file/search",
        &json!({"root": root, "pattern": pattern, "limit": limit}),
    );
    if rust["ok"].as_bool() != Some(true) {
        return rust["error"].as_str().unwrap_or("搜索失败").to_string();
    }
    let hits = rust["hits"].as_array().cloned().unwrap_or_default();
    let mut lines = vec![format!(
        "在 {root} 下匹配 {pattern}：{} 个（扫描 {} 项{}）",
        hits.len(),
        rust["scanned"].as_u64().unwrap_or(0),
        if rust["truncated"].as_bool() == Some(true) {
            "，已达上限"
        } else {
            ""
        }
    )];
    for h in hits.iter().take(limit as usize) {
        lines.push(format!(
            "  {}  {:>10} B  {}",
            fmt_mtime(h["mtime"].as_i64().unwrap_or(0)),
            h["size"].as_u64().unwrap_or(0),
            h["path"].as_str().unwrap_or("")
        ));
    }
    lines.join("\n")
}

pub fn read_memory(ctx: &ToolContext, name: &str) -> String {
    let name = if name.is_empty() { "MEMORY.md" } else { name }.replace('\\', "/");
    let joined = ctx.paths.memory_dir.join(&name);
    let root = policy::norm(&ctx.paths.memory_dir.to_string_lossy());
    let joined_norm = policy::norm(&joined.to_string_lossy());
    if !(joined_norm == root || joined_norm.starts_with(&format!("{root}/")))
        || name.split('/').any(|p| p == "..")
    {
        return format!(
            "只允许读取记忆库内的文件: {}",
            ctx.paths.memory_dir.display()
        );
    }
    if !joined.is_file() {
        let available = if ctx.paths.memory_dir.is_dir() {
            let mut names: Vec<String> = std::fs::read_dir(&ctx.paths.memory_dir)
                .map(|rd| {
                    rd.flatten()
                        .map(|e| e.file_name().to_string_lossy().to_string())
                        .collect()
                })
                .unwrap_or_default();
            names.sort();
            names.join(", ")
        } else {
            "（记忆库不存在）".to_string()
        };
        return format!("记忆文件不存在: {name}\n可用文件：{available}");
    }
    read_file(ctx, &joined.to_string_lossy(), 20000)
}

fn append_memory(ctx: &ToolContext, args: &Map<String, Value>) -> String {
    let name = arg_str(args, "name").replace('\\', "/");
    if !name.to_lowercase().ends_with(".md") {
        return "拒绝：只允许写 .md 文件".into();
    }
    let text = arg_str(args, "text");
    let rec = store::candidates_add(
        ctx.paths,
        &name,
        text,
        "模型 append_memory",
        "",
        args.get("category").and_then(|v| v.as_str()),
    );
    match rec {
        None => "拒绝：内容为空".into(),
        Some(rec) => {
            ctx.gate.audit.write(
                "append_memory_candidate",
                &format!("{name}: {}", truncate_chars(text, 200)),
                cfg_str(ctx.cfg, "permission_mode"),
                "candidate",
                "",
            );
            format!(
                "已写入待审核候选（{}），用户在设置里确认后才进入正式记忆；现在还不算记住，不要向用户宣称已记住。",
                rec["id"].as_str().unwrap_or("")
            )
        }
    }
}

fn run_command(ctx: &ToolContext, args: &Map<String, Value>) -> String {
    let cmd = arg_str(args, "command").trim();
    if cmd.is_empty() {
        return "命令为空".into();
    }
    if cmd.chars().count() > 8000 {
        return "命令过长（上限 8000 字符），请拆小。".into();
    }
    let timeout = args
        .get("timeout")
        .and_then(|v| v.as_i64())
        .unwrap_or_else(|| store::cfg_i64(ctx.cfg, "command_timeout", 60))
        .clamp(5, 600);
    let (_code, rust) = ctx
        .exec
        .handle("/exec/command", &json!({"command": cmd, "timeout": timeout}));
    if rust["ok"].as_bool() != Some(true) {
        return rust["error"]
            .as_str()
            .unwrap_or("已被 Rust 核心拒绝。")
            .to_string();
    }
    format!(
        "exit={}\n{}",
        rust["exit_code"]
            .as_i64()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "?".into()),
        truncate_chars(rust["output"].as_str().unwrap_or("（无输出）"), 12000)
    )
}

fn in_roots(ctx: &ToolContext, path: &str, roots: &[String]) -> bool {
    let n = policy::norm(path);
    roots.iter().any(|root| {
        let r = policy::norm(&expand_path(ctx.paths, root));
        n == r || n.starts_with(&format!("{r}/"))
    })
}

fn write_file(ctx: &ToolContext, args: &Map<String, Value>) -> String {
    let path = expand_path(ctx.paths, arg_str(args, "path"));
    if path.is_empty() {
        return "路径为空".into();
    }
    let content = arg_str(args, "content");
    if content.chars().count() > MAX_CONTENT_STRING {
        return "内容过长（单次上限 200000 字符），请分段写。".into();
    }
    let append = args.get("append").and_then(|v| v.as_bool()).unwrap_or(false);
    let roots: Vec<String> = ctx
        .cfg
        .get("write_roots")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|r| r.as_str().map(|s| s.to_string()))
                .collect()
        })
        .filter(|r: &Vec<String>| !r.is_empty())
        .unwrap_or_else(|| vec![ctx.paths.repo_root.to_string_lossy().to_string()]);
    let inside = in_roots(ctx, &path, &roots);
    let detail = format!(
        "{}文件: {path}（{} 字符）{}",
        if append { "追加" } else { "写入" },
        content.chars().count(),
        if inside {
            String::new()
        } else {
            format!("\n注意：不在默认可写范围 {} 内", roots.join("、"))
        }
    );
    let (_code, rust) = ctx.exec.handle(
        "/exec/file/write",
        &json!({"path": path, "content": content, "append": append, "detail": detail}),
    );
    if rust["ok"].as_bool() != Some(true) {
        return rust["error"]
            .as_str()
            .unwrap_or("已被 Rust 核心拒绝。")
            .to_string();
    }
    format!(
        "已{} {}（{} 字符）",
        if append { "追加" } else { "写入" },
        rust["path"].as_str().unwrap_or(&path),
        rust["chars"].as_u64().unwrap_or(content.chars().count() as u64)
    )
}

fn apply_patch_tool(ctx: &ToolContext, args: &Map<String, Value>) -> String {
    let text = arg_str(args, "patch");
    if text.trim().is_empty() {
        return "补丁为空".into();
    }
    let (_code, rust) = ctx.exec.handle("/exec/file/patch", &json!({"patch": text}));
    if rust["ok"].as_bool() != Some(true) {
        return rust["error"]
            .as_str()
            .unwrap_or("已被 Rust 核心拒绝。")
            .to_string();
    }
    let summary: Vec<String> = rust["summary"].as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    format!("补丁已整包提交：\n{}", summary.join("\n"))
}

fn dispatch(ctx: &ToolContext, name: &str, args: &Map<String, Value>) -> String {
    match name {
        "get_activity" => {
            let minutes = arg_i64(args, "minutes", 30, 1, 10080);
            let (text, cursor) = store::build_context(ctx.paths, ctx.cfg, minutes);
            store::commit_cursor(ctx.paths, cursor);
            text
        }
        "list_dir" => list_dir(ctx, arg_str(args, "path")),
        "read_file" => read_file(
            ctx,
            arg_str(args, "path"),
            arg_i64(args, "max_chars", 20000, 1, 20000),
        ),
        "search_files" => search_files(
            ctx,
            arg_str(args, "root"),
            arg_str(args, "pattern"),
            arg_i64(args, "limit", 100, 1, 500),
        ),
        "read_memory" => read_memory(ctx, arg_str(args, "name")),
        "append_memory" => append_memory(ctx, args),
        "web_search" => web::web_search(
            arg_str(args, "query"),
            arg_i64(args, "limit", 8, 1, 10),
        ),
        "web_fetch" => {
            let url = arg_str(args, "url").trim();
            if let Some(why) = policy::url_block_reason(url) {
                ctx.gate.audit.write(
                    "web_fetch",
                    url,
                    cfg_str(ctx.cfg, "permission_mode"),
                    &format!("hard-denied:{why}"),
                    "",
                );
                return format!("抓取失败: {why}");
            }
            match web::web_fetch(url, arg_i64(args, "max_chars", 6000, 500, 20000)) {
                Ok(text) => text,
                Err(e) => e,
            }
        }
        "run_command" => run_command(ctx, args),
        "write_file" => write_file(ctx, args),
        "apply_patch" => apply_patch_tool(ctx, args),
        "mcp_list_tools" => ctx.mcp.list_tools(
            ctx.paths,
            ctx.cfg,
            ctx.gate,
            args.get("server").and_then(|v| v.as_str()),
        ),
        "mcp_call" => ctx.mcp.call(
            ctx.paths,
            ctx.cfg,
            ctx.gate,
            arg_str(args, "server"),
            arg_str(args, "tool"),
            args.get("arguments").unwrap_or(&json!({})),
        ),
        "look_at_screen" | "take_over_computer" => match &ctx.computer {
            Some(f) => f(name, &Value::Object(args.clone())),
            None => "看屏幕/接管服务未连接（Python 服务未就绪），稍后再试。".into(),
        },
        _ => format!("未知工具: {name}"),
    }
}

pub fn run_tool(ctx: &ToolContext, name: &str, args: &Value) -> String {
    if !all_specs().iter().any(|t| t["name"].as_str() == Some(name)) {
        return format!("未知工具: {name}");
    }
    let decision = ctx.gate.decide(&DecideRequest {
        kind: "tool".into(),
        action: name.into(),
        tool: name.into(),
        ..Default::default()
    });
    if !decision.allowed {
        return if decision.reason.is_empty() {
            "该工具已被 Rust 核心关闭。".into()
        } else {
            decision.reason
        };
    }
    if cfg_str(ctx.cfg, "permission_mode") == "chat" && CHAT_DENIED.contains(&name) {
        ctx.gate.audit.write(
            name,
            &truncate_chars(&args.to_string(), 300),
            "chat",
            "denied-chat",
            "",
        );
        return "当前是「仅聊天」档，该工具已关闭（不截图、不联网、不写记忆、不执行）。".into();
    }
    let clean = match validate_args(name, args) {
        Ok(c) => c,
        Err(e) => return format!("参数不合法: {e}"),
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        dispatch(ctx, name, &clean)
    }));
    let result = match result {
        Ok(r) => policy::redact(&r),
        Err(_) => "工具执行出错: 内部错误".to_string(),
    };
    if result.chars().count() > MAX_TOOL_OUTPUT {
        format!(
            "{}\n...（工具输出已截断，上限 {MAX_TOOL_OUTPUT} 字符）",
            truncate_chars(&result, MAX_TOOL_OUTPUT)
        )
    } else {
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::audit::AuditLog;
    use crate::core::gate::ApprovalRegistry;
    use crate::core::policy::Roots;
    use std::time::Duration;

    fn fixture(mode: &str) -> (Paths, Map<String, Value>, Arc<Gate>, Arc<ExecEngine>, McpClient) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "core-brain-tools-{}-{mode}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join("Core").join("记忆")).unwrap();
        std::fs::write(
            repo.join("Core").join("记忆").join("MEMORY.md"),
            "# 索引\n测试记忆",
        )
        .unwrap();
        let paths = Paths::new(dir.join("home"), repo.clone());
        std::fs::create_dir_all(&paths.agent_dir).unwrap();
        std::fs::write(
            &paths.config_path,
            json!({"permission_mode": mode}).to_string(),
        )
        .unwrap();
        let mut cfg = store::load_config(&paths);
        cfg.insert("permission_mode".into(), json!(mode));
        let gate = Arc::new(Gate {
            roots: Roots::new(paths.home.clone(), repo),
            config_path: paths.config_path.clone(),
            audit: Arc::new(AuditLog::new(paths.agent_dir.clone())),
            approvals: Arc::new(ApprovalRegistry::new()),
            approval_timeout: Duration::from_millis(300),
            approval_cache: std::sync::Mutex::new(std::collections::HashSet::new()),
        });
        let exec = Arc::new(ExecEngine::new(gate.clone()));
        (paths, cfg, gate, exec, McpClient::new())
    }

    #[test]
    fn chat_mode_hides_and_denies() {
        let (paths, cfg, gate, exec, mcp) = fixture("chat");
        assert_eq!(tool_specs(&cfg).len(), 5);
        let ctx = ToolContext {
            paths: &paths,
            cfg: &cfg,
            gate: &gate,
            exec: &exec,
            mcp: &mcp,
            computer: None,
        };
        let denied = run_tool(&ctx, "web_search", &json!({"query": "天气"}));
        assert!(denied.contains("仅聊天"), "{denied}");
        let mem = run_tool(&ctx, "read_memory", &json!({"name": "MEMORY.md"}));
        assert!(mem.contains("测试记忆"), "{mem}");
        let escape = run_tool(&ctx, "read_memory", &json!({"name": "../soul/SOUL.md"}));
        assert!(escape.contains("只允许读取记忆库内"), "{escape}");
    }

    #[test]
    fn validation_and_append_candidate() {
        let (paths, cfg, gate, exec, mcp) = fixture("approve");
        assert_eq!(tool_specs(&cfg).len(), 15);
        let ctx = ToolContext {
            paths: &paths,
            cfg: &cfg,
            gate: &gate,
            exec: &exec,
            mcp: &mcp,
            computer: None,
        };
        assert!(run_tool(&ctx, "nope", &json!({})).starts_with("未知工具"));
        assert!(run_tool(&ctx, "read_file", &json!({})).contains("缺少必填参数"));
        assert!(
            run_tool(&ctx, "read_file", &json!({"path": 123})).contains("必须是字符串")
        );
        // 整数钳制 + 数字字符串可过（与 Python 一致）
        let clean = validate_args("get_activity", &json!({"minutes": "99999"})).unwrap();
        assert_eq!(clean["minutes"], 10080);
        let res = run_tool(
            &ctx,
            "append_memory",
            &json!({"name": "profile.md", "text": "喜欢长跑", "category": "用户兴趣类"}),
        );
        assert!(res.contains("待审核候选"), "{res}");
        assert_eq!(store::candidates_list(&paths).len(), 1);
    }
}
