//! Rust 执行引擎（第三阶段）：命令、文件、截图与电脑接管输入。
//!
//! 所有端点先经 `Gate::decide` 门控，再执行具体操作，并把执行结果写回
//! `Gate::audit`。平台相关能力仅在 Windows 编译，非 Windows 返回 501。

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde_json::{json, Value};

use super::gate::{DecideRequest, Decision, Gate};
use super::{patch, policy};

#[cfg(all(test,windows))]
pub(crate) const WEIXIN_EXE: &str = r"C:\Program Files\Tencent\Weixin\Weixin.exe";
const MAX_COMMAND_CHARS: usize = 8_000;
const MAX_WRITE_CHARS: usize = 200_000;
const MAX_READ_CHARS: usize = 20_000;
const BINARY_SAMPLE_BYTES: usize = 8_192;
const STREAM_CAP_BYTES: usize = 262_144;
const MAX_OUTPUT_CHARS: usize = 12_000;
const MAX_LIST_SCAN: usize = 5_000;
const MAX_LIST_RETURN: usize = 200;
const MAX_SEARCH_FILES: usize = 20_000;
const MAX_SEARCH_HITS: usize = 500;
const MAX_SEARCH_DEPTH: usize = 12;
const SEARCH_TIME_LIMIT: Duration = Duration::from_secs(10);
const MIN_SHOT_WIDTH: u32 = 320;
const MAX_SHOT_WIDTH: u32 = 1_280;
const MAX_PNG_BYTES: usize = 2_500_000;
const AUDIT_RESULT_CHARS: usize = 4_000;

// Lives only for one task. Gate checks precede lookup, and writes flush it.
#[derive(Default)]
pub struct ReadMemo {
    entries: std::cell::RefCell<std::collections::VecDeque<(Value,u64,std::time::SystemTime,Value)>>,
}
impl ReadMemo {
    pub fn clear(&self) {self.entries.borrow_mut().clear();}
}
pub struct ExecEngine {
    pub gate: Arc<Gate>,
}

impl ExecEngine {
    pub fn new(gate: Arc<Gate>) -> Self {
        ExecEngine { gate }
    }

    /// route 如 `/exec/command`；返回 `(HTTP 状态码, JSON)`。
    pub fn handle(&self, route: &str, body: &Value) -> (u16, Value) {
        if super::stopped() {return (409,json!({"ok":false,"error":"已停止。"}));}
        let route = route.split('?').next().unwrap_or(route);
        match route {
            "/exec/command" => self.handle_command(body),
            "/exec/file/write" => self.handle_file_write(body),
            "/exec/file/patch" => self.handle_file_patch(body),
            "/exec/file/read" => self.handle_file_read(body,None),
            "/exec/file/list" => self.handle_file_list(body),
            "/exec/file/search" => self.handle_file_search(body),
            "/exec/screenshot" => self.handle_screenshot(body),
            "/exec/input" => self.handle_input(body),
            _ => (404, json!({"ok": false, "error": "not found"})),
        }
    }

    // No shell parsing, command endpoint, arbitrary arguments or privilege escalation.
    // Only the argument-free GUI entry selected from the application inventory.
    #[cfg(windows)]
    pub(crate) fn launch_gui(&self, app:&super::brain::apps::AppEntry) -> Result<std::process::Child, String> {
        if super::stopped() { return Err("任务已停止".into()); }
        let path=app.path.as_str();
        let exe=Path::new(path);
        if !matches!(app.source.as_str(),"desktop"|"startmenu"|"apppaths"|"common"|"registry"|"startapps")
            || !exe.is_absolute() || path.starts_with(['\\','/']) || !path.to_lowercase().ends_with(".exe")
            || path.chars().any(char::is_control) || !exe.is_file() {
            return Err("找不到有效的本地应用入口".into());
        }
        let stem=exe.file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
        if stem.starts_with("unins") || stem.contains("uninstall") || stem.contains("卸载") {
            return Err("清单中的入口是卸载程序".into());
        }
        let detail = format!("Start-Process -FilePath '{}'",path.replace('\'',"''"));
        let decision = self.gate.decide(&DecideRequest {
            kind: "exec".into(), action: "run_command".into(), title: format!("打开{}",app.name),
            detail: detail.clone(), command: detail.clone(), check: "command".into(),
            ..Default::default()
        });
        if !decision.allowed {
            return Err(denied(decision).1["error"].as_str().unwrap_or("未获批准").into());
        }
        // PE OptionalHeader.Subsystem == IMAGE_SUBSYSTEM_WINDOWS_GUI.
        let gui=(|| -> std::io::Result<bool> {
            let mut f=File::open(exe)?;
            let mut word=[0;4];
            f.read_exact(&mut word)?;
            if &word[..2]!=b"MZ" {return Ok(false)}
            f.seek(SeekFrom::Start(60))?;
            f.read_exact(&mut word)?;
            let offset=u32::from_le_bytes(word) as u64;
            f.seek(SeekFrom::Start(offset))?;
            f.read_exact(&mut word)?;
            if &word!=b"PE\0\0" {return Ok(false)}
            f.seek(SeekFrom::Start(offset+92))?;
            f.read_exact(&mut word[..2])?;
            Ok(word[..2]==[2,0])
        })();
        let result = if !gui.unwrap_or(false) {
            Err("该入口不是可用的桌面程序".into())
        } else if super::stopped() {
            Err("任务已停止".to_owned())
        } else {
            Command::new(path).current_dir(Path::new(path).parent().unwrap())
                .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
                .spawn().map_err(|e| e.to_string())
        };
        let status = match &result {
            Ok(child) => format!("started pid={}", child.id()),
            Err(e) => format!("error: {e}"),
        };
        audit_result(&self.gate, "run_command", &detail, &decision, &status);
        result
    }

    fn handle_command(&self, body: &Value) -> (u16, Value) {
        let command = body
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let decision = self.gate.decide(&DecideRequest {
            kind: "exec".into(),
            action: "run_command".into(),
            title: "运行命令".into(),
            detail: command.clone(),
            command: command.clone(),
            check: "command".into(),
            ..Default::default()
        });
        if !decision.allowed {
            return denied(decision);
        }

        let action = "run_command";
        let detail = command.as_str();
        if command.trim().is_empty() {
            let msg = "command 不能为空";
            audit_result(
                &self.gate,
                action,
                detail,
                &decision,
                &format!("error: {msg}"),
            );
            return (400, json!({"ok": false, "error": msg}));
        }
        if command.chars().count() > MAX_COMMAND_CHARS {
            let msg = format!("command 超过 {MAX_COMMAND_CHARS} 字符");
            audit_result(
                &self.gate,
                action,
                detail,
                &decision,
                &format!("error: {msg}"),
            );
            return (400, json!({"ok": false, "error": msg}));
        }

        let timeout_secs = clamp_i64(body.get("timeout"), 60, 5, 600) as u64;

        #[cfg(not(windows))]
        {
            let msg = "命令执行仅支持 Windows";
            audit_result(
                &self.gate,
                action,
                detail,
                &decision,
                &format!("error: {msg}"),
            );
            return (501, json!({"ok": false, "error": msg}));
        }

        #[cfg(windows)]
        {
            // 集成修正：强制 UTF-8 输出，防中文乱码（受控通道包装）
            let wrapped = format!(
                "[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false);$OutputEncoding=[Console]::OutputEncoding;{command}"
            );
            let mut cmd = Command::new("powershell.exe");
            cmd.args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &wrapped]);
            cmd.current_dir(&self.gate.roots.home);
            configure_no_window(&mut cmd);
            match run_process(cmd, Duration::from_secs(timeout_secs)) {
                Ok(_) if super::stopped() => {
                    audit_result(&self.gate,action,detail,&decision,"cancelled: 任务已停止");
                    (409,json!({"ok":false,"error":"任务已停止。"}))
                }
                Ok(proc) if proc.timed_out => {
                    let msg = format!("命令执行超时（{timeout_secs} 秒），进程已终止");
                    audit_result(
                        &self.gate,
                        action,
                        detail,
                        &decision,
                        &format!("error: {msg}"),
                    );
                    (500, json!({"ok": false, "error": msg}))
                }
                Ok(proc) => {
                    let output = build_command_output(&proc.stdout, &proc.stderr);
                    let exit_code = proc.exit_code.unwrap_or(-1);
                    let audit = format!(
                        "ok exit_code={exit_code}; output={}",
                        truncate_chars(&output, 2_000)
                    );
                    audit_result(&self.gate, action, detail, &decision, &audit);
                    (
                        200,
                        json!({
                            "ok": true,
                            "exit_code": exit_code,
                            "output": output
                        }),
                    )
                }
                Err(err) => {
                    let msg = format!("启动命令失败: {err}");
                    audit_result(
                        &self.gate,
                        action,
                        detail,
                        &decision,
                        &format!("error: {msg}"),
                    );
                    (500, json!({"ok": false, "error": msg}))
                }
            }
        }
    }

    fn handle_file_write(&self, body: &Value) -> (u16, Value) {
        let raw_path = body.get("path").and_then(Value::as_str).unwrap_or("");
        let path = expand_home_prefix(raw_path, &self.gate.roots.home);
        let append = body.get("append").and_then(Value::as_bool).unwrap_or(false);
        let content_value = body.get("content").and_then(Value::as_str);
        let chars = content_value.map(|s| s.chars().count()).unwrap_or(0);
        let verb = if append {
            "追加文件"
        } else {
            "写入文件"
        };
        // 集成修正：Python 侧 detail 带可写范围提示，优先用它
        let detail = body
            .get("detail")
            .and_then(Value::as_str)
            .filter(|d| !d.is_empty())
            .map(|d| d.to_string())
            .unwrap_or_else(|| format!("{verb}: {path}（{chars} 字符）"));
        let decision = self.gate.decide(&DecideRequest {
            kind: "exec".into(),
            action: "write_file".into(),
            title: "写文件".into(),
            detail: detail.clone(),
            path: path.clone(),
            check: "write".into(),
            ..Default::default()
        });
        if !decision.allowed {
            return denied(decision);
        }

        let action = "write_file";
        if raw_path.trim().is_empty() {
            let msg = "path 不能为空";
            audit_result(
                &self.gate,
                action,
                &detail,
                &decision,
                &format!("error: {msg}"),
            );
            return (400, json!({"ok": false, "error": msg}));
        }
        let content = match content_value {
            Some(content) => content,
            None => {
                let msg = "content 必须是字符串";
                audit_result(
                    &self.gate,
                    action,
                    &detail,
                    &decision,
                    &format!("error: {msg}"),
                );
                return (400, json!({"ok": false, "error": msg}));
            }
        };
        if chars > MAX_WRITE_CHARS {
            let msg = format!("content 超过 {MAX_WRITE_CHARS} 字符");
            audit_result(
                &self.gate,
                action,
                &detail,
                &decision,
                &format!("error: {msg}"),
            );
            return (400, json!({"ok": false, "error": msg}));
        }

        let fs_path = Path::new(&path);
        if let Some(parent) = fs_path.parent() {
            if !parent.as_os_str().is_empty() {
                if let Err(err) = fs::create_dir_all(parent) {
                    let msg = format!("创建父目录失败: {err}");
                    audit_result(
                        &self.gate,
                        action,
                        &detail,
                        &decision,
                        &format!("error: {msg}"),
                    );
                    return (500, json!({"ok": false, "error": msg}));
                }
            }
        }

        let mut options = OpenOptions::new();
        options.create(true).write(true).read(true);
        if append {
            options.append(true);
        } else {
            options.truncate(true);
        }
        let result = options
            .open(fs_path)
            .and_then(|mut file| {
                use std::io::{Seek,SeekFrom};
                let start=if append {file.metadata()?.len()} else {0};
                file.write_all(content.as_bytes())?;
                file.flush()?;
                file.seek(SeekFrom::Start(start))?;
                let mut actual=vec![0u8;content.len()];
                file.read_exact(&mut actual)?;
                if actual!=content.as_bytes() || file.metadata()?.len()!=start+content.len() as u64 {
                    return Err(std::io::Error::other("写入后回读不一致，请检查是否有其他程序同时写入"));
                }
                Ok(())
            });
        match result {
            Ok(()) => {
                let audit = format!(
                    "ok: {} {} 字符 -> {}",
                    if append { "追加" } else { "写入" },
                    chars,
                    path
                );
                audit_result(&self.gate, action, &detail, &decision, &audit);
                (200, json!({"ok": true, "path": path, "chars": chars}))
            }
            Err(err) => {
                let msg = format!(
                    "{}失败: {err}",
                    if append {
                        "追加文件"
                    } else {
                        "写入文件"
                    }
                );
                audit_result(
                    &self.gate,
                    action,
                    &detail,
                    &decision,
                    &format!("error: {msg}"),
                );
                (500, json!({"ok": false, "error": msg}))
            }
        }
    }

    /// 事务补丁：多文件增/改/删整包提交，失败回滚（patch.rs）。
    /// 每个目标路径先过受保护区硬检，再整包过门控（一次审批）。
    fn handle_file_patch(&self, body: &Value) -> (u16, Value) {
        let text = body.get("patch").and_then(Value::as_str).unwrap_or("");
        let ops = match patch::parse_patch(text) {
            Ok(ops) => ops,
            Err(e) => return (400, json!({"ok": false, "error": e})),
        };
        let paths: Vec<String> = ops.iter()
            .map(|o| expand_home_prefix(&o.path, &self.gate.roots.home))
            .collect();
        // 受保护区/放行名单逐路径判定在 gate（check=patch），整包一次审批
        let detail = ops.iter().zip(&paths).map(|(o, p)| {
            let verb = match o.kind {
                patch::OpKind::Add => "新增",
                patch::OpKind::Update => "修改",
                patch::OpKind::Delete => "删除",
            };
            format!("{verb} {p}")
        }).collect::<Vec<_>>().join("\n");
        let decision = self.gate.decide(&DecideRequest {
            kind: "exec".into(),
            action: "apply_patch".into(),
            title: format!("事务补丁（{} 个文件）", ops.len()),
            detail: detail.clone(),
            path: paths.first().cloned().unwrap_or_default(),
            args_text: paths.join("\n"),
            check: "patch".into(),
            ..Default::default()
        });
        if !decision.allowed {
            return denied(decision);
        }
        // 路径展开后重组 ops 再执行
        let ops: Vec<patch::FileOp> = ops.into_iter().zip(&paths)
            .map(|(mut o, p)| { o.path = p.clone(); o })
            .collect();
        match patch::apply_ops(&ops) {
            Ok(summary) => {
                audit_result(&self.gate, "apply_patch", &detail, &decision,
                             &format!("ok: {}", summary.join("；")));
                (200, json!({"ok": true, "summary": summary}))
            }
            Err(e) => {
                audit_result(&self.gate, "apply_patch", &detail, &decision,
                             &format!("error: {e}"));
                (500, json!({"ok": false, "error": e}))
            }
        }
    }

    pub fn handle_file_read(&self, body: &Value, memo:Option<&ReadMemo>) -> (u16, Value) {
        if super::stopped() {return (409,json!({"ok":false,"error":"已停止。"}));}
        let raw_path = body.get("path").and_then(Value::as_str).unwrap_or("");
        let path = expand_home_prefix(raw_path, &self.gate.roots.home);
        let decision = self.gate.decide(&DecideRequest {
            kind: "check".into(),
            action: "read_file".into(),
            detail: path.clone(),
            path: path.clone(),
            check: "read".into(),
            ..Default::default()
        });
        if !decision.allowed {
            return denied(decision);
        }

        let action = "read_file";
        if raw_path.trim().is_empty() {
            let msg = "path 不能为空";
            audit_result(
                &self.gate,
                action,
                &path,
                &decision,
                &format!("error: {msg}"),
            );
            return (400, json!({"ok": false, "error": msg}));
        }
        let max_chars = clamp_i64(
            body.get("max_chars"),
            MAX_READ_CHARS as i64,
            1,
            MAX_READ_CHARS as i64,
        ) as usize;
        let fs_path = Path::new(&path);
        let meta = match fs::metadata(fs_path) {
            Ok(meta) if meta.is_file() => meta,
            other => {
                let missing=matches!(other,Err(ref e) if e.kind()==std::io::ErrorKind::NotFound);
                let msg = if missing {"文件不存在或不是普通文件"} else {"无法访问文件或不是普通文件"};
                audit_result(
                    &self.gate,
                    action,
                    &path,
                    &decision,
                    &format!("error: {msg}"),
                );
                return (404, json!({"ok": false, "error": msg,"missing":missing}));
            }
        };

        let stamp=meta.modified().ok();
        if let (Some(m),Some(t))=(memo,stamp) {
            if let Some((_,_,_,result))=m.entries.borrow().iter().rev()
                .find(|(k,n,ts,_)|k==body && *n==meta.len() && *ts==t) {
                audit_result(&self.gate,action,&path,&decision,"ok: 同任务复用未变化的文件");
                let mut cached=result.clone();
                cached["cached"]=json!(true);
                return (200,cached);
            }
        }
        let finish=|text:String,truncated:bool|{
            let result=json!({"ok":true,"text":text,"truncated":truncated});
            if let (Some(m),Some(t))=(memo,stamp) {
                let mut entries=m.entries.borrow_mut();
                if entries.len()>=6 {entries.pop_front();}
                entries.push_back((body.clone(),meta.len(),t,result.clone()));
            }
            (200,result)
        };
        let (file, sample) = match read_file_prefix(fs_path, BINARY_SAMPLE_BYTES) {
            Ok(value) => value,
            Err(err) => {
                let msg = format!("读取文件失败: {err}");
                audit_result(
                    &self.gate,
                    action,
                    &path,
                    &decision,
                    &format!("error: {msg}"),
                );
                return (500, json!({"ok": false, "error": msg}));
            }
        };
        if looks_binary(&sample) {
            let msg = "文件包含二进制内容，无法作为文本读取";
            audit_result(
                &self.gate,
                action,
                &path,
                &decision,
                &format!("error: {msg}"),
            );
            return (400, json!({"ok": false, "error": msg}));
        }

        let start = clamp_i64(body.get("start_line"), 1, 1, 10_000_000) as usize;
        let end = clamp_i64(body.get("end_line"), 10_000_000, 1, 10_000_000) as usize;
        let query = body.get("query").and_then(Value::as_str).unwrap_or("");
        if start > end || query.len() > 1024 {
            return (400,json!({"ok":false,"error":"行范围无效或查询过长"}));
        }
        if start > 1 || end < 10_000_000 || !query.is_empty() {
            let mut raw = Vec::new();
            if let Err(e) = file.take(8*1024*1024).read_to_end(&mut raw) {
                return (500,json!({"ok":false,"error":e.to_string()}));
            }
            let partial = meta.len() > raw.len() as u64;
            let decoded = String::from_utf8_lossy(&raw);
            let mut left = max_chars;
            let mut text = String::new();
            let mut truncated = partial;
            for (idx,line) in decoded.lines().enumerate().skip(start-1).take(end-start+1) {
                if !line.contains(query) { continue; }
                let row = format!("{}: {}\n",idx+1,line);
                let n = row.chars().take(left+1).count();
                text.extend(row.chars().take(left));
                if n > left { truncated = true; break; }
                left -= n;
            }
            audit_result(&self.gate,action,&path,&decision,"ok: 按行读取");
            return finish(text,truncated);
        }
        // 最多读取 max_chars 个 Unicode 字符可能占用的字节；足以完成 UTF-8 lossy 截断。
        let max_bytes = max_chars.saturating_mul(4).saturating_add(4);
        let mut bytes = Vec::new();
        if let Err(err) = file.take(max_bytes as u64).read_to_end(&mut bytes) {
            let msg = format!("读取文件失败: {err}");
            audit_result(
                &self.gate,
                action,
                &path,
                &decision,
                &format!("error: {msg}"),
            );
            return (500, json!({"ok": false, "error": msg}));
        }

        let decoded = String::from_utf8_lossy(&bytes);
        let mut text = String::new();
        let mut count = 0usize;
        let mut truncated = meta.len() > max_bytes as u64;
        for ch in decoded.chars() {
            if count >= max_chars {
                truncated = true;
                break;
            }
            text.push(ch);
            count += 1;
        }

        let audit = format!("ok: 读取 {count} 字符，truncated={truncated}");
        audit_result(&self.gate, action, &path, &decision, &audit);
        finish(text,truncated)
    }

    fn handle_file_list(&self, body: &Value) -> (u16, Value) {
        let raw_path = body.get("path").and_then(Value::as_str).unwrap_or("");
        let path = expand_home_prefix(raw_path, &self.gate.roots.home);
        let decision = self.gate.decide(&DecideRequest {
            kind: "check".into(),
            action: "list_dir".into(),
            detail: path.clone(),
            path: path.clone(),
            check: "read".into(),
            ..Default::default()
        });
        if !decision.allowed {
            return denied(decision);
        }

        let action = "list_dir";
        if raw_path.trim().is_empty() {
            let msg = "path 不能为空";
            audit_result(
                &self.gate,
                action,
                &path,
                &decision,
                &format!("error: {msg}"),
            );
            return (400, json!({"ok": false, "error": msg}));
        }
        match fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => {}
            _ => {
                let msg = "目录不存在或不是目录";
                audit_result(
                    &self.gate,
                    action,
                    &path,
                    &decision,
                    &format!("error: {msg}"),
                );
                return (404, json!({"ok": false, "error": msg}));
            }
        }
        let reader = match fs::read_dir(&path) {
            Ok(reader) => reader,
            Err(err) => {
                let msg = format!("读取目录失败: {err}");
                audit_result(
                    &self.gate,
                    action,
                    &path,
                    &decision,
                    &format!("error: {msg}"),
                );
                return (500, json!({"ok": false, "error": msg}));
            }
        };

        let mut items: Vec<ListItem> = Vec::new();
        let mut scanned = 0usize;
        let mut scan_more = false;
        for entry_result in reader {
            if scanned >= MAX_LIST_SCAN {
                scan_more = true;
                break;
            }
            let entry = match entry_result {
                Ok(entry) => entry,
                Err(_) => continue,
            };
            scanned += 1;
            let file_type = entry.file_type().ok();
            let meta = entry.metadata().ok();
            let is_dir = meta
                .as_ref()
                .map(|m| m.is_dir())
                .or_else(|| file_type.as_ref().map(|t| t.is_dir()))
                .unwrap_or(false);
            let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let mtime = meta.as_ref().map(unix_mtime).unwrap_or(0);
            items.push(ListItem {
                name: entry.file_name().to_string_lossy().into_owned(),
                is_dir,
                size,
                mtime,
            });
        }

        items.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.name.cmp(&b.name))
        });
        let return_truncated = items.len() > MAX_LIST_RETURN;
        if return_truncated {
            items.truncate(MAX_LIST_RETURN);
        }
        let truncated = scan_more || return_truncated;
        let entries: Vec<Value> = items
            .iter()
            .map(|item| {
                json!({
                    "name": item.name,
                    "is_dir": item.is_dir,
                    "size": item.size,
                    "mtime": item.mtime
                })
            })
            .collect();
        let audit = format!(
            "ok: entries={} scanned={scanned} truncated={truncated}",
            entries.len()
        );
        audit_result(&self.gate, action, &path, &decision, &audit);
        (
            200,
            json!({
                "ok": true,
                "path": path,
                "entries": entries,
                "total_scanned": scanned,
                "truncated": truncated
            }),
        )
    }

    fn handle_file_search(&self, body: &Value) -> (u16, Value) {
        let raw_root = body.get("root").and_then(Value::as_str).unwrap_or("");
        let root = expand_home_prefix(raw_root, &self.gate.roots.home);
        let pattern = body
            .get("pattern")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let detail = format!("{root} / {pattern}");
        let decision = self.gate.decide(&DecideRequest {
            kind: "check".into(),
            action: "search_files".into(),
            detail: detail.clone(),
            path: root.clone(),
            check: "read".into(),
            ..Default::default()
        });
        if !decision.allowed {
            return denied(decision);
        }

        let action = "search_files";
        if raw_root.trim().is_empty() {
            let msg = "root 不能为空";
            audit_result(
                &self.gate,
                action,
                &detail,
                &decision,
                &format!("error: {msg}"),
            );
            return (400, json!({"ok": false, "error": msg}));
        }
        let pattern_len = pattern.chars().count();
        if pattern_len == 0
            || pattern_len > 200
            || pattern.contains('/')
            || pattern.contains('\\')
            || pattern.contains("..")
            || pattern.contains('\0')
        {
            let msg = "pattern 必须是 1..=200 字符的文件名通配，且不能包含 /、\\ 或 ..";
            audit_result(
                &self.gate,
                action,
                &detail,
                &decision,
                &format!("error: {msg}"),
            );
            return (400, json!({"ok": false, "error": msg}));
        }
        match fs::metadata(&root) {
            Ok(meta) if meta.is_dir() => {}
            _ => {
                let msg = "搜索根目录不存在或不是目录";
                audit_result(
                    &self.gate,
                    action,
                    &detail,
                    &decision,
                    &format!("error: {msg}"),
                );
                return (404, json!({"ok": false, "error": msg}));
            }
        }
        let limit = clamp_i64(body.get("limit"), 100, 1, 500) as usize;
        let started = Instant::now();
        let mut stack: Vec<(PathBuf, usize)> = vec![(PathBuf::from(&root), 0)];
        let mut scanned = 0usize;
        let mut hits: Vec<SearchHit> = Vec::new();
        let mut truncated = false;
        let mut stop = false;

        while let Some((dir, depth)) = stack.pop() {
            if stop {
                break;
            }
            if started.elapsed() >= SEARCH_TIME_LIMIT {
                truncated = true;
                break;
            }
            let reader = match fs::read_dir(&dir) {
                Ok(reader) => reader,
                Err(_) => continue,
            };
            for entry_result in reader {
                if started.elapsed() >= SEARCH_TIME_LIMIT {
                    truncated = true;
                    stop = true;
                    break;
                }
                let entry = match entry_result {
                    Ok(entry) => entry,
                    Err(_) => continue,
                };
                let entry_path = entry.path();
                let entry_path_text = entry_path.to_string_lossy().into_owned();
                if policy::sensitive_read_reason(&entry_path_text, &self.gate.roots).is_some() {
                    continue;
                }
                let file_type = match entry.file_type() {
                    Ok(file_type) => file_type,
                    Err(_) => continue,
                };
                if file_type.is_dir() {
                    if depth < MAX_SEARCH_DEPTH {
                        stack.push((entry_path, depth + 1));
                    } else {
                        truncated = true;
                    }
                    continue;
                }
                if !file_type.is_file() {
                    continue;
                }
                if scanned >= MAX_SEARCH_FILES {
                    truncated = true;
                    stop = true;
                    break;
                }
                scanned += 1;
                let name = entry.file_name().to_string_lossy().into_owned();
                if wildcard_match(&pattern, &name) {
                    if hits.len() >= MAX_SEARCH_HITS {
                        truncated = true;
                        stop = true;
                        break;
                    }
                    let meta = entry.metadata().ok();
                    hits.push(SearchHit {
                        path: entry_path_text,
                        size: meta.as_ref().map(|m| m.len()).unwrap_or(0),
                        mtime: meta.as_ref().map(unix_mtime).unwrap_or(0),
                    });
                }
            }
        }

        hits.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| a.path.cmp(&b.path)));
        if hits.len() > limit {
            hits.truncate(limit);
            truncated = true;
        }
        let hit_values: Vec<Value> = hits
            .iter()
            .map(|hit| {
                json!({
                    "path": hit.path,
                    "size": hit.size,
                    "mtime": hit.mtime
                })
            })
            .collect();
        let audit = format!(
            "ok: hits={} scanned={scanned} truncated={truncated}",
            hit_values.len()
        );
        audit_result(&self.gate, action, &detail, &decision, &audit);
        (
            200,
            json!({
                "ok": true,
                "hits": hit_values,
                "scanned": scanned,
                "truncated": truncated
            }),
        )
    }

    fn handle_screenshot(&self, body: &Value) -> (u16, Value) {
        // 集成修正：purpose=look 每次审批；purpose=takeover 已在接管开始
        // 确认过，只过聊天档工具门，避免接管每步弹审批。
        let purpose = body.get("purpose").and_then(Value::as_str).unwrap_or("look");
        let detail_owned = body
            .get("detail")
            .and_then(Value::as_str)
            .filter(|d| !d.is_empty())
            .unwrap_or("截取当前屏幕发给模型查看")
            .to_string();
        let detail = detail_owned.as_str();
        let action = "look_at_screen";
        let decision = if purpose == "takeover" {
            self.gate.decide(&DecideRequest {
                kind: "tool".into(),
                action: "take_over_computer".into(),
                title: "接管电脑".into(),
                detail: detail.into(),
                tool: "take_over_computer".into(),
                ..Default::default()
            })
        } else {
            self.gate.decide(&DecideRequest {
                kind: "approve_only".into(),
                action: action.into(),
                title: "看屏幕（截图将上传给模型）".into(),
                detail: detail.into(),
                ..Default::default()
            })
        };
        if !decision.allowed {
            return denied(decision);
        }

        #[cfg(not(windows))]
        {
            let msg = "截图仅支持 Windows";
            audit_result(
                &self.gate,
                action,
                detail,
                &decision,
                &format!("error: {msg}"),
            );
            return (501, json!({"ok": false, "error": msg}));
        }

        #[cfg(windows)]
        {
            let width = clamp_i64(
                body.get("width"),
                MAX_SHOT_WIDTH as i64,
                MIN_SHOT_WIDTH as i64,
                MAX_SHOT_WIDTH as i64,
            ) as u32;
            match capture_screenshot(width) {
                Ok(shot) => {
                    let audit = format!(
                        "ok: {}x{} phys {}x{} png={} bytes",
                        shot.width,
                        shot.height,
                        shot.phys_width,
                        shot.phys_height,
                        shot.png.len()
                    );
                    audit_result(&self.gate, action, detail, &decision, &audit);
                    (
                        200,
                        json!({
                            "ok": true,
                            "png_base64": base64_encode(&shot.png),
                            "width": shot.width,
                            "height": shot.height,
                            "phys_width": shot.phys_width,
                            "phys_height": shot.phys_height
                        }),
                    )
                }
                Err(err) => {
                    audit_result(
                        &self.gate,
                        action,
                        detail,
                        &decision,
                        &format!("error: {err}"),
                    );
                    (500, json!({"ok": false, "error": err}))
                }
            }
        }
    }

    fn handle_input(&self, body: &Value) -> (u16, Value) {
        let action_name = body
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let args = body.get("args").cloned().unwrap_or(Value::Null);
        let detail = format!("输入动作: {action_name}");
        let decision = self.gate.decide(&DecideRequest {
            kind: "tool".into(),
            action: "take_over_computer".into(),
            title: "接管电脑".into(),
            detail: detail.clone(),
            tool: "take_over_computer".into(),
            ..Default::default()
        });
        if !decision.allowed {
            return denied(decision);
        }

        let audit_action = "take_over_computer";
        #[cfg(not(windows))]
        {
            let msg = "电脑输入模拟仅支持 Windows";
            audit_result(
                &self.gate,
                audit_action,
                &detail,
                &decision,
                &format!("error: {msg}"),
            );
            return (501, json!({"ok": false, "error": msg}));
        }

        #[cfg(windows)]
        {
            match execute_input_windows(&action_name, &args) {
                Ok(action) => {
                    audit_result(
                        &self.gate,
                        audit_action,
                        &detail,
                        &decision,
                        &format!("ok: {action}"),
                    );
                    (200, json!({"ok": true, "action": action}))
                }
                Err(failure) => {
                    audit_result(
                        &self.gate,
                        audit_action,
                        &detail,
                        &decision,
                        &format!("error: {}", failure.error),
                    );
                    let mut out = json!({"ok": false, "error": failure.error});
                    if let Some(dec) = failure.decision {
                        if let Some(obj) = out.as_object_mut() {
                            obj.insert("decision".into(), Value::String(dec));
                        }
                    }
                    (failure.status, out)
                }
            }
        }
    }
}

struct ListItem {
    name: String,
    is_dir: bool,
    size: u64,
    mtime: u64,
}

struct SearchHit {
    path: String,
    size: u64,
    mtime: u64,
}

struct ProcessResult {
    timed_out: bool,
    exit_code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn denied(decision: Decision) -> (u16, Value) {
    (
        403,
        json!({
            "ok": false,
            "error": decision.reason,
            "decision": decision.decision
        }),
    )
}

fn audit_result(gate: &Gate, action: &str, detail: &str, decision: &Decision, result: &str) {
    let clipped = truncate_chars(result, AUDIT_RESULT_CHARS);
    gate.audit
        .write(action, detail, &decision.mode, &decision.decision, &clipped);
}

fn number_as_i64(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                Some(value)
            } else if let Some(value) = number.as_u64() {
                Some(if value > i64::MAX as u64 {
                    i64::MAX
                } else {
                    value as i64
                })
            } else {
                number.as_f64().map(|value| {
                    if !value.is_finite() {
                        0
                    } else if value >= i64::MAX as f64 {
                        i64::MAX
                    } else if value <= i64::MIN as f64 {
                        i64::MIN
                    } else {
                        value.round() as i64
                    }
                })
            }
        }
        _ => None,
    }
}

fn clamp_i64(value: Option<&Value>, default: i64, min: i64, max: i64) -> i64 {
    number_as_i64(value).unwrap_or(default).clamp(min, max)
}

fn expand_home_prefix(raw: &str, home: &Path) -> String {
    let home_string = home.to_string_lossy();
    let lower = raw.to_ascii_lowercase();
    for prefix in ["%userprofile%", "$home"] {
        if lower.starts_with(prefix) {
            return format!("{}{}", home_string, &raw[prefix.len()..]);
        }
    }
    if raw == "~" {
        return home_string.into_owned();
    }
    if raw.len() > 1 && (raw.starts_with("~/") || raw.starts_with("~\\")) {
        return format!("{}{}", home_string, &raw[1..]);
    }
    raw.to_string()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    text.chars().take(max_chars).collect()
}

fn build_command_output(stdout: &[u8], stderr: &[u8]) -> String {
    let stdout = String::from_utf8_lossy(stdout);
    let stderr = String::from_utf8_lossy(stderr);
    let stdout = stdout.trim_end_matches(['\r', '\n']);
    let stderr = stderr.trim_end_matches(['\r', '\n']);

    let mut merged = String::new();
    if !stdout.is_empty() {
        merged.push_str(stdout);
    }
    if !stderr.is_empty() {
        if !merged.is_empty() {
            merged.push('\n');
        }
        merged.push_str("[stderr]\n");
        merged.push_str(stderr);
    }
    if merged.is_empty() {
        "（无输出）".to_string()
    } else {
        truncate_chars(&merged, MAX_OUTPUT_CHARS)
    }
}

fn read_file_prefix(path: &Path, limit: usize) -> std::io::Result<(File, Vec<u8>)> {
    let mut file = File::open(path)?;
    let mut prefix = Vec::with_capacity(limit.min(BINARY_SAMPLE_BYTES));
    let mut chunk = [0u8; 8_192];
    while prefix.len() < limit {
        let want = (limit - prefix.len()).min(chunk.len());
        let read = file.read(&mut chunk[..want])?;
        if read == 0 {
            break;
        }
        prefix.extend_from_slice(&chunk[..read]);
    }
    file.seek(SeekFrom::Start(0))?;
    Ok((file, prefix))
}

fn looks_binary(sample: &[u8]) -> bool {
    if sample.is_empty() {
        return false;
    }
    if sample.contains(&0) {
        return true;
    }
    let text = String::from_utf8_lossy(sample);
    let mut total = 0usize;
    let mut bad = 0usize;
    for ch in text.chars() {
        total += 1;
        let code = ch as u32;
        let allowed_whitespace = matches!(ch, '\n' | '\r' | '\t' | '\u{000C}');
        if ch == '\u{FFFD}' || code == 0x7F || (code < 0x20 && !allowed_whitespace) {
            bad += 1;
        }
    }
    total > 0 && bad.saturating_mul(100) > total.saturating_mul(30)
}

fn unix_mtime(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn read_stream_limited<R: Read>(mut reader: R, limit: usize) -> Vec<u8> {
    let mut kept = Vec::with_capacity(limit.min(8_192));
    let mut buffer = [0u8; 8_192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                let remaining = limit.saturating_sub(kept.len());
                if remaining > 0 {
                    let take = read.min(remaining);
                    kept.extend_from_slice(&buffer[..take]);
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    kept
}

fn run_process(mut cmd: Command, timeout: Duration) -> std::io::Result<ProcessResult> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    // Windows Job Object：子进程整棵树绑定，超时/结束时整树终止，
    // 后代进程不能脱离继续写文件或占网络（KILL_ON_JOB_CLOSE）。
    #[cfg(windows)]
    let job = job::Job::attach(&child);
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("无法捕获 stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| std::io::Error::other("无法捕获 stderr"))?;
    let stdout_thread = thread::spawn(move || read_stream_limited(stdout, STREAM_CAP_BYTES));
    let stderr_thread = thread::spawn(move || read_stream_limited(stderr, STREAM_CAP_BYTES));

    let started = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }
        }
        if super::stopped() || started.elapsed() >= timeout {
            timed_out = true;
            #[cfg(windows)]
            if let Some(j) = &job {
                j.terminate();
            }
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        thread::sleep(Duration::from_millis(20));
    };

    // 主进程已结束：关闭 Job 杀掉仍握着管道的后代，避免 join 挂死，
    // 也保证命令派生的后台进程不脱离本次执行存活。
    #[cfg(windows)]
    drop(job);
    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();
    Ok(ProcessResult {
        timed_out,
        exit_code: status.and_then(|status| status.code()),
        stdout,
        stderr,
    })
}


// ---------------------------------------------------------- Job Object
#[cfg(windows)]
pub(crate) mod job {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimitInfo {
        basic: BasicLimitInfo,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[repr(C)]
    #[derive(Default)]
    struct BasicLimitInfo {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(attrs: *mut c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            job: *mut c_void,
            class: i32,
            info: *mut c_void,
            len: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn TerminateJobObject(job: *mut c_void, exit_code: u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;

    pub struct Job(*mut c_void);
    // 句柄只在本线程内使用（run_process 同步执行），跨线程不共享。
    unsafe impl Send for Job {}

    impl Job {
        pub fn attach(child: &Child) -> Option<Job> {
            unsafe {
                let handle = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
                if handle.is_null() {
                    return None;
                }
                let mut info = ExtendedLimitInfo::default();
                info.basic.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    handle,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    &mut info as *mut _ as *mut c_void,
                    std::mem::size_of::<ExtendedLimitInfo>() as u32,
                );
                if ok == 0 {
                    eprintln!("job setinfo failed err={}", GetLastError());
                    CloseHandle(handle);
                    return None;
                }
                if AssignProcessToJobObject(handle, child.as_raw_handle() as *mut c_void) == 0 {
                    eprintln!("job assign failed err={}", GetLastError());
                    CloseHandle(handle);
                    return None;
                }
                Some(Job(handle))
            }
        }
        pub fn terminate(&self) {
            unsafe { TerminateJobObject(self.0, 1) };
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // KILL_ON_JOB_CLOSE：关句柄即整树终止
            unsafe { CloseHandle(self.0) };
        }
    }
}

#[cfg(windows)]
fn configure_no_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0F) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn utf16le_base64(text: &str) -> String {
    let mut bytes = Vec::with_capacity(text.len().saturating_mul(2));
    for unit in text.encode_utf16() {
        bytes.push((unit & 0xFF) as u8);
        bytes.push((unit >> 8) as u8);
    }
    base64_encode(&bytes)
}

fn wildcard_match(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.to_lowercase().chars().collect();
    let name: Vec<char> = name.to_lowercase().chars().collect();
    let mut pi = 0usize;
    let mut ni = 0usize;
    let mut star: Option<usize> = None;
    let mut star_match = 0usize;

    while ni < name.len() {
        if pi < pattern.len() && (pattern[pi] == '?' || pattern[pi] == name[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < pattern.len() && pattern[pi] == '*' {
            star = Some(pi);
            star_match = ni;
            pi += 1;
        } else if let Some(star_pos) = star {
            pi = star_pos + 1;
            star_match += 1;
            ni = star_match;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }
    pi == pattern.len()
}

fn key_vk(name: &str) -> Option<u16> {
    let key = name.trim().to_ascii_lowercase();
    match key.as_str() {
        "enter" => Some(0x0D),
        "esc" => Some(0x1B),
        "tab" => Some(0x09),
        "space" => Some(0x20),
        "backspace" => Some(0x08),
        "delete" => Some(0x2E),
        "home" => Some(0x24),
        "end" => Some(0x23),
        "pageup" => Some(0x21),
        "pagedown" => Some(0x22),
        "up" => Some(0x26),
        "down" => Some(0x28),
        "left" => Some(0x25),
        "right" => Some(0x27),
        "ctrl" => Some(0x11),
        "alt" => Some(0x12),
        "shift" => Some(0x10),
        "win" => Some(0x5B),
        _ => {
            let bytes = key.as_bytes();
            if bytes.len() == 1 && bytes[0].is_ascii_lowercase() {
                return Some((bytes[0] - b'a' + b'A') as u16);
            }
            if bytes.len() == 1 && bytes[0].is_ascii_digit() {
                return Some(bytes[0] as u16);
            }
            if let Some(rest) = key.strip_prefix('f') {
                if let Ok(number) = rest.parse::<u16>() {
                    if (1..=12).contains(&number) {
                        return Some(0x70 + number - 1);
                    }
                }
            }
            None
        }
    }
}

fn is_extended_key(vk: u16) -> bool {
    matches!(
        vk,
        0x21..=0x28 | 0x2D | 0x2E | 0x5B | 0x5C | 0x5D | 0x6F | 0x90 | 0xA3 | 0xA5
    )
}

fn norm_to_pixel(value: i64, extent: i32) -> i32 {
    if extent <= 1 {
        return 0;
    }
    let normalized = value.clamp(0, 999);
    let max_pixel = i64::from(extent - 1);
    ((normalized * max_pixel + 499) / 999) as i32
}

fn pixel_to_absolute(relative_pixel: i32, extent: i32) -> i32 {
    if extent <= 1 {
        return 0;
    }
    let max_pixel = i64::from(extent - 1);
    let pixel = i64::from(relative_pixel.clamp(0, extent - 1));
    ((pixel * 65_535 + max_pixel / 2) / max_pixel) as i32
}

fn normalized_to_physical_pixel(value: i64, origin: i32, extent: i32) -> i32 {
    origin.saturating_add(norm_to_pixel(value, extent))
}

fn parse_wxh(token: &str) -> Option<(u32, u32)> {
    let (left, right) = token.split_once('x').or_else(|| token.split_once('X'))?;
    let width = left.trim().parse::<u32>().ok()?;
    let height = right.trim().parse::<u32>().ok()?;
    if width > 0 && height > 0 {
        Some((width, height))
    } else {
        None
    }
}

fn parse_screenshot_dims(stdout: &str) -> Option<(u32, u32, u32, u32)> {
    for raw_line in stdout.lines().rev() {
        let line = raw_line.trim().trim_start_matches('\u{FEFF}');
        if line.is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(line) {
            let dims = (
                value.get("width").and_then(Value::as_u64),
                value.get("height").and_then(Value::as_u64),
                value.get("phys_width").and_then(Value::as_u64),
                value.get("phys_height").and_then(Value::as_u64),
            );
            if let (Some(width), Some(height), Some(phys_width), Some(phys_height)) = dims {
                if width > 0
                    && height > 0
                    && phys_width > 0
                    && phys_height > 0
                    && width <= u32::MAX as u64
                    && height <= u32::MAX as u64
                    && phys_width <= u32::MAX as u64
                    && phys_height <= u32::MAX as u64
                {
                    return Some((
                        width as u32,
                        height as u32,
                        phys_width as u32,
                        phys_height as u32,
                    ));
                }
            }
        }
        let pairs: Vec<(u32, u32)> = line.split_whitespace().filter_map(parse_wxh).collect();
        if pairs.len() >= 2 {
            return Some((pairs[0].0, pairs[0].1, pairs[1].0, pairs[1].1));
        }
        if let Some(pair) = pairs.first() {
            return Some((pair.0, pair.1, pair.0, pair.1));
        }
    }
    None
}

fn ps_single_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn build_screenshot_script(target_width: u32, temp_path: &str) -> String {
    let template = r#"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
Add-Type -AssemblyName System.Drawing
Add-Type -AssemblyName System.Windows.Forms
$vs = [System.Windows.Forms.SystemInformation]::VirtualScreen
$physW = [int]$vs.Width
$physH = [int]$vs.Height
if ($physW -le 0 -or $physH -le 0) { throw 'invalid physical screen size' }
$targetW = __TARGET_WIDTH__
$outW = $physW
$outH = $physH
if ($targetW -lt $physW) {
    $outW = $targetW
    $outH = [Math]::Max(1, [int][Math]::Round($physH * ($targetW / [double]$physW)))
}
$outPath = __OUT_PATH__
$full = New-Object System.Drawing.Bitmap -ArgumentList $physW, $physH
$g1 = [System.Drawing.Graphics]::FromImage($full)
try {
    $g1.CopyFromScreen($vs.X, $vs.Y, 0, 0, $full.Size)
    if ($outW -eq $physW -and $outH -eq $physH) {
        $full.Save($outPath, [System.Drawing.Imaging.ImageFormat]::Png)
    } else {
        $small = New-Object System.Drawing.Bitmap -ArgumentList $outW, $outH
        $g2 = [System.Drawing.Graphics]::FromImage($small)
        try {
            $g2.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
            $g2.DrawImage($full, 0, 0, $outW, $outH)
            $small.Save($outPath, [System.Drawing.Imaging.ImageFormat]::Png)
        } finally {
            $g2.Dispose()
            $small.Dispose()
        }
    }
} finally {
    $g1.Dispose()
    $full.Dispose()
}
Write-Output ('{{"width":{0},"height":{1},"phys_width":{2},"phys_height":{3}}}' -f $outW, $outH, $physW, $physH)
"#;
    template
        .replace("__TARGET_WIDTH__", &target_width.to_string())
        .replace("__OUT_PATH__", &ps_single_quoted(temp_path))
}

#[cfg(windows)]
struct Screenshot {
    png: Vec<u8>,
    width: u32,
    height: u32,
    phys_width: u32,
    phys_height: u32,
}

#[cfg(windows)]
fn capture_screenshot(mut width: u32) -> Result<Screenshot, String> {
    width = width.clamp(MIN_SHOT_WIDTH, MAX_SHOT_WIDTH);
    loop {
        let shot = capture_screenshot_once(width)?;
        if shot.png.len() <= MAX_PNG_BYTES || shot.width <= MIN_SHOT_WIDTH {
            return Ok(shot);
        }
        let next = ((shot.width * 3) / 4).max(MIN_SHOT_WIDTH);
        if next >= shot.width {
            return Ok(shot);
        }
        width = next;
    }
}

#[cfg(windows)]
fn capture_screenshot_once(target_width: u32) -> Result<Screenshot, String> {
    let temp_path = std::env::temp_dir().join(format!(
        "core-screenshot-{}-{:016x}.png",
        std::process::id(),
        rand::random::<u64>()
    ));
    let temp_text = temp_path.to_string_lossy().into_owned();
    let script = build_screenshot_script(target_width, &temp_text);
    let encoded = utf16le_base64(&script);
    let mut cmd = Command::new("powershell.exe");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-OutputFormat",
        "Text",
        "-EncodedCommand",
        &encoded,
    ]);
    configure_no_window(&mut cmd);
    let proc = match run_process(cmd, Duration::from_secs(30)) {
        Ok(proc) => proc,
        Err(err) => {
            let _ = fs::remove_file(&temp_path);
            return Err(format!("启动截图脚本失败: {err}"));
        }
    };
    if proc.timed_out {
        let _ = fs::remove_file(&temp_path);
        return Err("截图超时".into());
    }
    if proc.exit_code != Some(0) {
        let _ = fs::remove_file(&temp_path);
        let detail = process_error_text(&proc);
        return Err(format!("截图脚本失败: {detail}"));
    }
    let png = match fs::read(&temp_path) {
        Ok(bytes) => bytes,
        Err(err) => {
            let _ = fs::remove_file(&temp_path);
            return Err(format!("读取截图临时文件失败: {err}"));
        }
    };
    let _ = fs::remove_file(&temp_path);
    if png.is_empty() {
        return Err("截图结果为空".into());
    }
    let stdout = String::from_utf8_lossy(&proc.stdout);
    let (width, height, phys_width, phys_height) = parse_screenshot_dims(&stdout)
        .ok_or_else(|| format!("无法解析截图尺寸: {}", stdout.trim()))?;
    Ok(Screenshot {
        png,
        width,
        height,
        phys_width,
        phys_height,
    })
}

#[cfg(windows)]
fn process_error_text(proc: &ProcessResult) -> String {
    let stderr = String::from_utf8_lossy(&proc.stderr);
    let stdout = String::from_utf8_lossy(&proc.stdout);
    let text = if !stderr.trim().is_empty() {
        stderr.trim()
    } else {
        stdout.trim()
    };
    if text.is_empty() {
        format!("退出码 {:?}", proc.exit_code)
    } else {
        truncate_chars(text, 1_000)
    }
}

struct InputFailure {
    status: u16,
    error: String,
    decision: Option<String>,
}

impl InputFailure {
    fn bad(error: impl Into<String>) -> Self {
        InputFailure {
            status: 400,
            error: error.into(),
            decision: None,
        }
    }

    fn internal(error: impl Into<String>) -> Self {
        InputFailure {
            status: 500,
            error: error.into(),
            decision: None,
        }
    }

    fn hard_denied(reason: &str) -> Self {
        InputFailure {
            status: 403,
            error: format!("硬拦截：{reason}"),
            decision: Some(format!("hard-denied:{reason}")),
        }
    }
}

fn required_i64(args: &Value, key: &str) -> Result<i64, InputFailure> {
    number_as_i64(args.get(key)).ok_or_else(|| InputFailure::bad(format!("缺少或无效参数: {key}")))
}

#[cfg(windows)]
fn execute_input_windows(action: &str, args: &Value) -> Result<String, InputFailure> {
    match action {
        "click" => {
            let x = required_i64(args, "x")?;
            let y = required_i64(args, "y")?;
            mouse_click(x, y, MouseButton::Left, 1)?;
        }
        "double_click" => {
            let x = required_i64(args, "x")?;
            let y = required_i64(args, "y")?;
            mouse_click(x, y, MouseButton::Left, 2)?;
        }
        "triple_click" => {
            let x = required_i64(args, "x")?;
            let y = required_i64(args, "y")?;
            mouse_click(x, y, MouseButton::Left, 3)?;
        }
        "right_click" => {
            let x = required_i64(args, "x")?;
            let y = required_i64(args, "y")?;
            mouse_click(x, y, MouseButton::Right, 1)?;
        }
        "middle_click" => {
            let x = required_i64(args, "x")?;
            let y = required_i64(args, "y")?;
            mouse_click(x, y, MouseButton::Middle, 1)?;
        }
        "move" => {
            let x = required_i64(args, "x")?;
            let y = required_i64(args, "y")?;
            let bounds = query_virtual_screen()?;
            let (abs_x, abs_y) = normalized_to_absolute_pair(x, y, bounds);
            send_mouse_event(
                abs_x,
                abs_y,
                0,
                win::MOUSEEVENTF_MOVE | win::MOUSEEVENTF_ABSOLUTE | win::MOUSEEVENTF_VIRTUALDESK,
            )?;
        }
        "drag_and_drop" => {
            let x = required_i64(args, "x")?;
            let y = required_i64(args, "y")?;
            let end_x = required_i64(args, "end_x")?;
            let end_y = required_i64(args, "end_y")?;
            mouse_drag(x, y, end_x, end_y)?;
        }
        "type" => {
            let text = args
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| InputFailure::bad("缺少或无效参数: text"))?;
            let press_enter = args
                .get("press_enter")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            input_type_text(text, press_enter)?;
        }
        "press_key" => {
            let key = args
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| InputFailure::bad("缺少或无效参数: key"))?;
            let vk = key_vk(key).ok_or_else(|| InputFailure::bad(format!("未知键名: {key}")))?;
            send_key_event(vk, false)?;
            send_key_event(vk, true)?;
        }
        "hotkey" => {
            input_hotkey(args)?;
        }
        "scroll" => {
            let direction = args
                .get("direction")
                .and_then(Value::as_str)
                .ok_or_else(|| InputFailure::bad("缺少或无效参数: direction"))?
                .trim()
                .to_ascii_lowercase();
            // 集成修正：模型给 magnitude_in_pixels（约 100px 一格）
            let amount = match args.get("amount") {
                Some(_) => clamp_i64(args.get("amount"), 3, 1, 20),
                None => {
                    let mag = clamp_i64(
                        args.get("magnitude_in_pixels")
                            .or_else(|| args.get("magnitude")),
                        300, 1, 2000);
                    ((mag + 50) / 100).clamp(1, 20)
                }
            };
            let delta = (amount * 120) as i32;
            let (flags, data) = match direction.as_str() {
                "up" => (win::MOUSEEVENTF_WHEEL, delta as u32),
                "down" => (win::MOUSEEVENTF_WHEEL, (-delta) as u32),
                "right" => (win::MOUSEEVENTF_HWHEEL, delta as u32),
                "left" => (win::MOUSEEVENTF_HWHEEL, (-delta) as u32),
                _ => return Err(InputFailure::bad(format!("未知滚动方向: {direction}"))),
            };
            send_mouse_event(0, 0, data, flags)?;
        }
        "wait" => {
            let seconds = args
                .get("seconds")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .clamp(0.0, 10.0);
            thread::sleep(Duration::from_secs_f64(seconds));
        }
        "take_screenshot" => {}
        _ => return Err(InputFailure::bad(format!("未知输入动作: {action}"))),
    }
    Ok(action.to_string())
}

#[cfg(windows)]
fn query_virtual_screen() -> Result<(i32, i32, i32, i32), InputFailure> {
    let metrics = unsafe {
        (
            win::GetSystemMetrics(win::SM_XVIRTUALSCREEN),
            win::GetSystemMetrics(win::SM_YVIRTUALSCREEN),
            win::GetSystemMetrics(win::SM_CXVIRTUALSCREEN),
            win::GetSystemMetrics(win::SM_CYVIRTUALSCREEN),
        )
    };
    if metrics.2 > 0 && metrics.3 > 0 {
        Ok(metrics)
    } else {
        let fallback = unsafe {
            (
                0,
                0,
                win::GetSystemMetrics(win::SM_CXSCREEN),
                win::GetSystemMetrics(win::SM_CYSCREEN),
            )
        };
        if fallback.2 > 0 && fallback.3 > 0 {
            Ok(fallback)
        } else {
            Err(InputFailure::internal("无法获取屏幕尺寸"))
        }
    }
}

fn normalized_to_absolute_pair(x: i64, y: i64, bounds: (i32, i32, i32, i32)) -> (i32, i32) {
    let physical_x = normalized_to_physical_pixel(x, bounds.0, bounds.2);
    let physical_y = normalized_to_physical_pixel(y, bounds.1, bounds.3);
    let relative_x = (physical_x - bounds.0).clamp(0, (bounds.2 - 1).max(0));
    let relative_y = (physical_y - bounds.1).clamp(0, (bounds.3 - 1).max(0));
    (
        pixel_to_absolute(relative_x, bounds.2),
        pixel_to_absolute(relative_y, bounds.3),
    )
}

#[cfg(windows)]
enum MouseButton {
    Left,
    Right,
    Middle,
}

#[cfg(windows)]
fn mouse_click(x: i64, y: i64, button: MouseButton, count: usize) -> Result<(), InputFailure> {
    let bounds = query_virtual_screen()?;
    let (abs_x, abs_y) = normalized_to_absolute_pair(x, y, bounds);
    send_mouse_event(
        abs_x,
        abs_y,
        0,
        win::MOUSEEVENTF_MOVE | win::MOUSEEVENTF_ABSOLUTE | win::MOUSEEVENTF_VIRTUALDESK,
    )?;
    thread::sleep(Duration::from_millis(20));
    let (down, up) = match button {
        MouseButton::Left => (win::MOUSEEVENTF_LEFTDOWN, win::MOUSEEVENTF_LEFTUP),
        MouseButton::Right => (win::MOUSEEVENTF_RIGHTDOWN, win::MOUSEEVENTF_RIGHTUP),
        MouseButton::Middle => (win::MOUSEEVENTF_MIDDLEDOWN, win::MOUSEEVENTF_MIDDLEUP),
    };
    for index in 0..count {
        send_mouse_event(0, 0, 0, down)?;
        send_mouse_event(0, 0, 0, up)?;
        if index + 1 < count {
            thread::sleep(Duration::from_millis(50));
        }
    }
    Ok(())
}

#[cfg(windows)]
fn mouse_drag(start_x: i64, start_y: i64, end_x: i64, end_y: i64) -> Result<(), InputFailure> {
    let bounds = query_virtual_screen()?;
    let (start_abs_x, start_abs_y) = normalized_to_absolute_pair(start_x, start_y, bounds);
    let (end_abs_x, end_abs_y) = normalized_to_absolute_pair(end_x, end_y, bounds);
    send_mouse_event(
        start_abs_x,
        start_abs_y,
        0,
        win::MOUSEEVENTF_MOVE | win::MOUSEEVENTF_ABSOLUTE | win::MOUSEEVENTF_VIRTUALDESK,
    )?;
    thread::sleep(Duration::from_millis(20));
    send_mouse_event(0, 0, 0, win::MOUSEEVENTF_LEFTDOWN)?;

    let mut move_error = None;
    for step in 1..=20 {
        let progress = step as f64 / 20.0;
        let abs_x = start_abs_x + ((end_abs_x - start_abs_x) as f64 * progress).round() as i32;
        let abs_y = start_abs_y + ((end_abs_y - start_abs_y) as f64 * progress).round() as i32;
        if let Err(err) = send_mouse_event(
            abs_x,
            abs_y,
            0,
            win::MOUSEEVENTF_MOVE | win::MOUSEEVENTF_ABSOLUTE | win::MOUSEEVENTF_VIRTUALDESK,
        ) {
            move_error = Some(err);
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    let release_result = send_mouse_event(0, 0, 0, win::MOUSEEVENTF_LEFTUP);
    release_result?;
    if let Some(err) = move_error {
        return Err(err);
    }
    Ok(())
}

#[cfg(windows)]
fn input_type_text(text: &str, press_enter: bool) -> Result<(), InputFailure> {
    if let Some(reason) = policy::hard_deny_command(text) {
        return Err(InputFailure::hard_denied(&reason));
    }
    for unit in text.encode_utf16() {
        let down = win::INPUT {
            r#type: win::INPUT_KEYBOARD,
            u: win::INPUT_UNION {
                ki: win::KEYBDINPUT {
                    w_vk: 0,
                    w_scan: unit,
                    dw_flags: win::KEYEVENTF_UNICODE,
                    time: 0,
                    dw_extra_info: 0,
                },
            },
        };
        let up = win::INPUT {
            r#type: win::INPUT_KEYBOARD,
            u: win::INPUT_UNION {
                ki: win::KEYBDINPUT {
                    w_vk: 0,
                    w_scan: unit,
                    dw_flags: win::KEYEVENTF_UNICODE | win::KEYEVENTF_KEYUP,
                    time: 0,
                    dw_extra_info: 0,
                },
            },
        };
        send_inputs(&[down, up])?;
    }
    if press_enter {
        send_key_event(0x0D, false)?;
        send_key_event(0x0D, true)?;
    }
    Ok(())
}

#[cfg(windows)]
fn input_hotkey(args: &Value) -> Result<(), InputFailure> {
    let values = args
        .get("keys")
        .and_then(Value::as_array)
        .ok_or_else(|| InputFailure::bad("缺少或无效参数: keys"))?;
    if values.is_empty() {
        return Err(InputFailure::bad("keys 不能为空"));
    }
    let mut keys = Vec::with_capacity(values.len());
    for value in values {
        let name = value
            .as_str()
            .ok_or_else(|| InputFailure::bad("keys 中的每一项都必须是字符串"))?;
        let vk = key_vk(name).ok_or_else(|| InputFailure::bad(format!("未知键名: {name}")))?;
        keys.push(vk);
    }

    for (pressed, &vk) in keys.iter().enumerate() {
        if let Err(err) = send_key_event(vk, false) {
            for &previous in keys[..pressed].iter().rev() {
                let _ = send_key_event(previous, true);
            }
            return Err(err);
        }
    }
    thread::sleep(Duration::from_millis(20));
    let mut release_error = None;
    for &vk in keys.iter().rev() {
        if let Err(err) = send_key_event(vk, true) {
            if release_error.is_none() {
                release_error = Some(err);
            }
        }
    }
    if let Some(err) = release_error {
        return Err(err);
    }
    Ok(())
}

#[cfg(windows)]
fn send_key_event(vk: u16, key_up: bool) -> Result<(), InputFailure> {
    let mut flags = if key_up { win::KEYEVENTF_KEYUP } else { 0 };
    if is_extended_key(vk) {
        flags |= win::KEYEVENTF_EXTENDEDKEY;
    }
    let input = win::INPUT {
        r#type: win::INPUT_KEYBOARD,
        u: win::INPUT_UNION {
            ki: win::KEYBDINPUT {
                w_vk: vk,
                w_scan: 0,
                dw_flags: flags,
                time: 0,
                dw_extra_info: 0,
            },
        },
    };
    send_inputs(&[input])
}

#[cfg(windows)]
fn send_mouse_event(dx: i32, dy: i32, mouse_data: u32, flags: u32) -> Result<(), InputFailure> {
    let input = win::INPUT {
        r#type: win::INPUT_MOUSE,
        u: win::INPUT_UNION {
            mi: win::MOUSEINPUT {
                dx,
                dy,
                mouse_data,
                dw_flags: flags,
                time: 0,
                dw_extra_info: 0,
            },
        },
    };
    send_inputs(&[input])
}

#[cfg(windows)]
fn send_inputs(inputs: &[win::INPUT]) -> Result<(), InputFailure> {
    let sent = unsafe {
        win::SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<win::INPUT>() as i32,
        )
    };
    if sent == inputs.len() as u32 {
        Ok(())
    } else {
        Err(InputFailure::internal(format!(
            "SendInput 失败（{sent}/{}）",
            inputs.len()
        )))
    }
}

#[allow(clippy::upper_case_acronyms)]
#[cfg(windows)]
mod win {
    pub const INPUT_MOUSE: u32 = 0;
    pub const INPUT_KEYBOARD: u32 = 1;

    pub const MOUSEEVENTF_MOVE: u32 = 0x0001;
    pub const MOUSEEVENTF_LEFTDOWN: u32 = 0x0002;
    pub const MOUSEEVENTF_LEFTUP: u32 = 0x0004;
    pub const MOUSEEVENTF_RIGHTDOWN: u32 = 0x0008;
    pub const MOUSEEVENTF_RIGHTUP: u32 = 0x0010;
    pub const MOUSEEVENTF_MIDDLEDOWN: u32 = 0x0020;
    pub const MOUSEEVENTF_MIDDLEUP: u32 = 0x0040;
    pub const MOUSEEVENTF_WHEEL: u32 = 0x0800;
    pub const MOUSEEVENTF_HWHEEL: u32 = 0x1000;
    pub const MOUSEEVENTF_VIRTUALDESK: u32 = 0x4000;
    pub const MOUSEEVENTF_ABSOLUTE: u32 = 0x8000;

    pub const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
    pub const KEYEVENTF_KEYUP: u32 = 0x0002;
    pub const KEYEVENTF_UNICODE: u32 = 0x0004;

    pub const SM_CXSCREEN: i32 = 0;
    pub const SM_CYSCREEN: i32 = 1;
    pub const SM_XVIRTUALSCREEN: i32 = 76;
    pub const SM_YVIRTUALSCREEN: i32 = 77;
    pub const SM_CXVIRTUALSCREEN: i32 = 78;
    pub const SM_CYVIRTUALSCREEN: i32 = 79;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct MOUSEINPUT {
        pub dx: i32,
        pub dy: i32,
        pub mouse_data: u32,
        pub dw_flags: u32,
        pub time: u32,
        pub dw_extra_info: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct KEYBDINPUT {
        pub w_vk: u16,
        pub w_scan: u16,
        pub dw_flags: u32,
        pub time: u32,
        pub dw_extra_info: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct HARDWAREINPUT {
        pub u_msg: u32,
        pub w_param_l: u16,
        pub w_param_h: u16,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub union INPUT_UNION {
        pub mi: MOUSEINPUT,
        pub ki: KEYBDINPUT,
        pub hi: HARDWAREINPUT,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct INPUT {
        pub r#type: u32,
        pub u: INPUT_UNION,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        pub fn GetSystemMetrics(n_index: i32) -> i32;
        pub fn SendInput(c_inputs: u32, p_inputs: *const INPUT, cb_size: i32) -> u32;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::super::audit::AuditLog;
    use super::super::gate::ApprovalRegistry;
    use super::super::policy::Roots;

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn timeout_kills_whole_process_tree() {
        // 父 PowerShell 派生子进程 3 秒后写文件，自身睡 30 秒；
        // 1 秒超时后整树应被 Job Object 终止，文件永不出现。
        let dir = std::env::temp_dir().join(format!("core-job-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("descendant-wrote.txt");
        let script = format!(
            "Start-Process powershell -ArgumentList '-NoProfile','-Command',\"Start-Sleep 3; Set-Content -Path '{}' -Value x\" -WindowStyle Hidden; Start-Sleep 30",
            marker.display()
        );
        let mut cmd = Command::new("powershell.exe");
        cmd.args(["-NoProfile", "-Command", &script]);
        configure_no_window(&mut cmd);
        let r = run_process(cmd, Duration::from_secs(1)).unwrap();
        assert!(r.timed_out);
        thread::sleep(Duration::from_secs(4));
        assert!(!marker.exists(), "后代进程应在超时后被整树终止");
        let _ = fs::remove_dir_all(&dir);
    }

    fn gate_with_mode(mode: &str) -> (Arc<Gate>, TempDir) {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "core-exec-test-{}-{}-{}",
            std::process::id(),
            mode,
            seq
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".wbagent")).unwrap();
        let config_path = dir.join(".wbagent").join("config.json");
        fs::write(&config_path, format!("{{\"permission_mode\":\"{mode}\"}}")).unwrap();
        let roots = Roots::new(dir.clone(), dir.join("repo"));
        let audit = Arc::new(AuditLog::new(dir.join(".wbagent")));
        let gate = Arc::new(Gate {
            roots,
            config_path,
            audit,
            approvals: Arc::new(ApprovalRegistry::new()),
            approval_timeout: Duration::from_millis(200),
            approval_cache: std::sync::Mutex::new(std::collections::HashSet::new()),
        });
        (gate, TempDir(dir))
    }

    #[test]
    fn wildcard_matching_is_case_insensitive() {
        assert!(wildcard_match("*.txt", "README.TXT"));
        assert!(wildcard_match("a?c", "AbC"));
        assert!(wildcard_match("report-*-?.md", "Report-Q4-1.MD"));
        assert!(wildcard_match("*", "anything"));
        assert!(wildcard_match("a**b", "ab"));
        assert!(wildcard_match("??", "A1"));
        assert!(!wildcard_match("*.txt", "readme.md"));
        assert!(!wildcard_match("a?c", "ac"));
        assert!(!wildcard_match("abc", "abcd"));
    }

    #[test]
    fn base64_encoding_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(utf16le_base64("AB"), "QQBCAA==");
    }

    #[test]
    fn key_name_mapping() {
        assert_eq!(key_vk("enter"), Some(0x0D));
        assert_eq!(key_vk("ESC"), Some(0x1B));
        assert_eq!(key_vk("PageUp"), Some(0x21));
        assert_eq!(key_vk("pagedown"), Some(0x22));
        assert_eq!(key_vk("A"), Some(0x41));
        assert_eq!(key_vk("z"), Some(0x5A));
        assert_eq!(key_vk("9"), Some(0x39));
        assert_eq!(key_vk("f1"), Some(0x70));
        assert_eq!(key_vk("F12"), Some(0x7B));
        assert_eq!(key_vk("win"), Some(0x5B));
        assert_eq!(key_vk("unknown"), None);
        assert_eq!(key_vk("f13"), None);
        assert_eq!(key_vk(""), None);
    }

    #[test]
    fn coordinate_conversion() {
        assert_eq!(norm_to_pixel(0, 1_920), 0);
        assert_eq!(norm_to_pixel(500, 1_920), 960);
        assert_eq!(norm_to_pixel(1_000, 1_920), 1_919);
        assert_eq!(norm_to_pixel(-10, 1_920), 0);
        assert_eq!(norm_to_pixel(2_000, 1_920), 1_919);
        assert_eq!(norm_to_pixel(500, 1), 0);
        assert_eq!(pixel_to_absolute(0, 1_920), 0);
        assert_eq!(pixel_to_absolute(1_919, 1_920), 65_535);
        assert_eq!(normalized_to_physical_pixel(999, -1_920, 1_920), -1);
        assert_eq!(
            normalized_to_absolute_pair(0, 0, (0, 0, 1_920, 1_080)),
            (0, 0)
        );
        assert_eq!(
            normalized_to_absolute_pair(999, 999, (0, 0, 1_920, 1_080)),
            (65_535, 65_535)
        );
    }

    #[test]
    fn output_merge_and_truncation() {
        assert_eq!(build_command_output(b"", b""), "（无输出）");
        assert_eq!(build_command_output(b"hello\r\n", b""), "hello");
        assert_eq!(
            build_command_output(b"out\n", b"err\n"),
            "out\n[stderr]\nerr"
        );
        let long = "a".repeat(MAX_OUTPUT_CHARS + 500);
        let truncated = truncate_chars(&long, MAX_OUTPUT_CHARS);
        assert_eq!(truncated.chars().count(), MAX_OUTPUT_CHARS);
        assert_eq!(truncate_chars("你好abc", 3), "你好a");
        let merged = build_command_output(long.as_bytes(), b"tail");
        assert_eq!(merged.chars().count(), MAX_OUTPUT_CHARS);
    }

    #[test]
    fn limited_stream_keeps_prefix_and_drains() {
        let data = vec![b'x'; 300_000];
        let cursor = std::io::Cursor::new(data);
        let kept = read_stream_limited(cursor, STREAM_CAP_BYTES);
        assert_eq!(kept.len(), STREAM_CAP_BYTES);
        assert!(kept.iter().all(|byte| *byte == b'x'));
    }

    #[test]
    fn path_expansion_and_binary_detection() {
        let home = Path::new(r"C:\Users\tester");
        assert_eq!(
            expand_home_prefix("~/notes.txt", home),
            r"C:\Users\tester/notes.txt"
        );
        assert_eq!(expand_home_prefix("~", home), r"C:\Users\tester");
        assert_eq!(
            expand_home_prefix("%USERPROFILE%\\Desktop\\a.txt", home),
            r"C:\Users\tester\Desktop\a.txt"
        );
        assert_eq!(
            expand_home_prefix("$HOME/project", home),
            r"C:\Users\tester/project"
        );
        assert_eq!(expand_home_prefix("relative.txt", home), "relative.txt");
        assert!(looks_binary(b"abc\0def"));
        assert!(looks_binary(&[0x01, 0x02, 0x03, 0x04]));
        assert!(!looks_binary("正常 UTF-8 文本\n".as_bytes()));
    }

    #[test]
    fn screenshot_script_and_dims() {
        let script = build_screenshot_script(800, r"C:\Temp\shot's.png");
        assert!(script.contains("CopyFromScreen"));
        assert!(script.contains("System.Drawing"));
        assert!(script.contains("$targetW = 800"));
        assert!(script.contains(r"C:\Temp\shot''s.png"));
        // -f 格式串的字面花括号必须双写，否则 PowerShell 抛
        // FormatException 使已存盘的截图也报 500（2026-12-15 真机根因）。
        assert!(script.contains(r#"('{{"width":{0}"#));
        assert!(script.contains("$ProgressPreference = 'SilentlyContinue'"));
        assert_eq!(
            parse_screenshot_dims(
                r#"{"width":800,"height":600,"phys_width":1920,"phys_height":1080}"#
            ),
            Some((800, 600, 1_920, 1_080))
        );
        assert_eq!(
            parse_screenshot_dims("800x600 1920x1080\n"),
            Some((800, 600, 1_920, 1_080))
        );
    }

    #[test]
    fn file_write_read_list_and_search_roundtrip() {
        let (gate, _temp) = gate_with_mode("full");
        let root = gate.roots.home.clone();
        let engine = ExecEngine::new(gate);

        let target = root.join("notes").join("hello.txt");
        let target_text = target.to_string_lossy().into_owned();
        let (code, value) = engine.handle(
            "/exec/file/write",
            &json!({"path": target_text, "content": "你好world\n", "append": false}),
        );
        assert_eq!(code, 200, "{value}");
        assert_eq!(value["ok"], true);
        assert_eq!(value["chars"], 8);

        let (code, value) = engine.handle(
            "/exec/file/write",
            &json!({"path": target_text, "content": "追加", "append": true}),
        );
        assert_eq!(code, 200, "{value}");

        let (code, value) = engine.handle(
            "/exec/file/read",
            &json!({"path": target_text, "max_chars": 20_000}),
        );
        assert_eq!(code, 200, "{value}");
        assert_eq!(value["text"], "你好world\n追加");
        assert_eq!(value["truncated"], false);

        let (code, value) = engine.handle(
            "/exec/file/read",
            &json!({"path": target_text, "max_chars": 4}),
        );
        assert_eq!(code, 200, "{value}");
        assert_eq!(value["text"], "你好wo");
        assert_eq!(value["truncated"], true);

        let binary_path = root.join("data.bin");
        fs::write(&binary_path, [0u8, 1, 2, 3, 4]).unwrap();
        let (code, value) = engine.handle(
            "/exec/file/read",
            &json!({"path": binary_path.to_string_lossy()}),
        );
        assert_eq!(code, 400);
        assert_eq!(value["ok"], false);
        assert!(value["error"].as_str().unwrap().contains("二进制"));

        let listing = root.join("listing");
        fs::create_dir_all(listing.join("sub")).unwrap();
        fs::write(listing.join("b.txt"), "b").unwrap();
        fs::write(listing.join("A.txt"), "a").unwrap();
        fs::write(listing.join("data.bin"), [1u8, 2, 3]).unwrap();
        fs::create_dir_all(listing.join("notes")).unwrap();
        let (code, value) = engine.handle(
            "/exec/file/list",
            &json!({"path": listing.to_string_lossy()}),
        );
        assert_eq!(code, 200, "{value}");
        let names: Vec<&str> = value["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["name"].as_str())
            .collect();
        assert_eq!(names, vec!["A.txt", "b.txt", "data.bin", "notes", "sub"]);
        assert!(value["total_scanned"].as_u64().unwrap() >= 5);
        assert_eq!(value["truncated"], false);

        let search_root = root.join("search_root");
        fs::create_dir_all(search_root.join("nested")).unwrap();
        fs::write(search_root.join("alpha.txt"), "alpha").unwrap();
        fs::write(search_root.join("nested").join("BETA.TXT"), "beta").unwrap();
        fs::write(search_root.join("nested").join(".env"), "SECRET=1").unwrap();
        fs::write(search_root.join("nested").join("ignore.log"), "log").unwrap();
        let (code, value) = engine.handle(
            "/exec/file/search",
            &json!({"root": search_root.to_string_lossy(), "pattern": "*.txt", "limit": 100}),
        );
        assert_eq!(code, 200, "{value}");
        assert_eq!(value["ok"], true);
        let hits: Vec<&str> = value["hits"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|hit| hit["path"].as_str())
            .collect();
        assert_eq!(hits.len(), 2, "hits={hits:?}");
        assert!(hits.iter().any(|path| path.ends_with("alpha.txt")));
        assert!(hits.iter().any(|path| path.ends_with("BETA.TXT")));

        let (code, value) = engine.handle(
            "/exec/file/search",
            &json!({"root": search_root.to_string_lossy(), "pattern": "*", "limit": 100}),
        );
        assert_eq!(code, 200, "{value}");
        let all_hits = value["hits"].as_array().unwrap();
        assert!(!all_hits
            .iter()
            .any(|hit| hit["path"].as_str().unwrap().ends_with(".env")));

        let (code, value) = engine.handle(
            "/exec/file/search",
            &json!({"root": search_root.to_string_lossy(), "pattern": "*", "limit": 1}),
        );
        assert_eq!(code, 200);
        assert_eq!(value["hits"].as_array().unwrap().len(), 1);
        assert_eq!(value["truncated"], true);

        let (code, value) = engine.handle(
            "/exec/file/search",
            &json!({"root": search_root.to_string_lossy(), "pattern": "../*"}),
        );
        assert_eq!(code, 400);
        assert_eq!(value["ok"], false);
    }

    #[test]
    fn chat_mode_denies_command_and_write_but_allows_read() {
        let (gate, _temp) = gate_with_mode("chat");
        let readable = gate.roots.home.join("readable.txt");
        fs::write(&readable, "visible").unwrap();
        let engine = ExecEngine::new(gate);

        let (code, value) = engine.handle("/exec/command", &json!({"command": "Write-Output hi"}));
        assert_eq!(code, 403, "{value}");
        assert_eq!(value["ok"], false);
        assert_eq!(value["decision"], "denied-chat");

        let (code, value) = engine.handle(
            "/exec/file/write",
            &json!({"path": "new.txt", "content": "x"}),
        );
        assert_eq!(code, 403, "{value}");
        assert_eq!(value["decision"], "denied-chat");

        let (code, value) = engine.handle(
            "/exec/file/read",
            &json!({"path": readable.to_string_lossy()}),
        );
        assert_eq!(code, 200, "{value}");
        assert_eq!(value["text"], "visible");
    }

    #[test]
    fn full_mode_still_hard_denies_protected_write_and_read() {
        let (gate, _temp) = gate_with_mode("full");
        let engine = ExecEngine::new(gate);

        let (code, value) = engine.handle(
            "/exec/file/write",
            &json!({"path": r"C:\Windows\System32\evil.dll", "content": "x"}),
        );
        assert_eq!(code, 403, "{value}");
        assert!(value["decision"]
            .as_str()
            .unwrap()
            .starts_with("hard-denied:"));

        let (code, value) = engine.handle(
            "/exec/file/read",
            &json!({"path": r"C:\Users\tester\.ssh\id_rsa"}),
        );
        assert_eq!(code, 403, "{value}");
        assert!(value["decision"]
            .as_str()
            .unwrap()
            .starts_with("hard-denied:"));
    }

    #[test]
    fn validation_rejects_invalid_inputs_after_gate() {
        let (gate, _temp) = gate_with_mode("full");
        let engine = ExecEngine::new(gate);

        let (code, _) = engine.handle("/exec/command", &json!({"command": ""}));
        assert_eq!(code, 400);
        let long_command = "x".repeat(MAX_COMMAND_CHARS + 1);
        let (code, _) = engine.handle("/exec/command", &json!({"command": long_command}));
        assert_eq!(code, 400);

        let long_content = "x".repeat(MAX_WRITE_CHARS + 1);
        let (code, _) = engine.handle(
            "/exec/file/write",
            &json!({"path": "too-big.txt", "content": long_content}),
        );
        assert_eq!(code, 400);

        let (code, _) = engine.handle("/exec/unknown", &json!({}));
        assert_eq!(code, 404);
    }

    #[cfg(windows)]
    #[test]
    fn weixin_respects_chat_mode() {
        let (gate, _temp) = gate_with_mode("chat");
        assert!(ExecEngine::new(gate).launch_gui(&crate::core::brain::apps::AppEntry {
            name:"微信".into(),path:WEIXIN_EXE.into(),source:"desktop".into(),category:"聊天".into()
        }).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_command_executes_echo() {
        let (gate, _temp) = gate_with_mode("full");
        let engine = ExecEngine::new(gate);
        let (code, value) = engine.handle(
            "/exec/command",
            &json!({"command": "Write-Output 'hello-core'", "timeout": 10}),
        );
        assert_eq!(code, 200, "{value}");
        assert_eq!(value["ok"], true);
        assert_eq!(value["exit_code"], 0);
        assert!(value["output"].as_str().unwrap().contains("hello-core"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_input_struct_layout_matches_win32() {
        let expected = if cfg!(target_pointer_width = "64") {
            40
        } else {
            28
        };
        assert_eq!(std::mem::size_of::<win::INPUT>(), expected);
        assert_eq!(
            std::mem::size_of::<win::MOUSEINPUT>(),
            if cfg!(target_pointer_width = "64") {
                32
            } else {
                24
            }
        );
    }
}
