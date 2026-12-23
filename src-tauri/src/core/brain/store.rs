//! 脑子存储层（换脑子第一阶段）：config / budget / candidates /
//! session / context / privacy 的 Rust 等价实现，数据格式与 Python
//! 版逐字兼容（同一 config.json、llm_budget.json、candidates.jsonl、
//! sessions/*.jsonl、context_state.json），双跑与回滚不丢数据。

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use super::super::policy;

pub fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn fmt_local(ts: f64, fmt: &str) -> String {
    chrono::DateTime::from_timestamp(ts as i64, 0)
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format(fmt)
                .to_string()
        })
        .unwrap_or_default()
}

pub fn now_str() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

pub fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect()
    }
}

#[derive(Clone, Debug)]
pub struct Paths {
    pub home: PathBuf,
    pub agent_dir: PathBuf, // ~/.wbagent
    pub repo_root: PathBuf,
    pub config_path: PathBuf,
    pub memory_dir: PathBuf,
    pub soul_path: PathBuf,
    pub perception_dir: PathBuf,
}

impl Paths {
    pub fn new(home: PathBuf, repo_root: PathBuf) -> Self {
        let agent_dir = home.join(".wbagent");
        Paths {
            config_path: agent_dir.join("config.json"),
            memory_dir: repo_root.join("Core").join("记忆"),
            soul_path: repo_root.join("Core").join("soul").join("SOUL.md"),
            perception_dir: agent_dir.join("perception"),
            home,
            agent_dir,
            repo_root,
        }
    }
}

// ---------------------------------------------------------------- config
pub fn config_defaults(repo_root: &Path) -> Map<String, Value> {
    let mut m = Map::new();
    let mut put = |k: &str, v: Value| {
        m.insert(k.to_string(), v);
    };
    put("provider", json!("deepseek"));
    put("api_key", json!(""));
    put("model", json!(""));
    put("base_url", json!(""));
    put("hotkey", json!("Win+`"));
    put("voice_hotkey", json!("Ctrl+Alt+V"));
    put("asr_endpoint", json!("https://api.deepseek.com/v1/tools/asr"));
    put("context_minutes", json!(60));
    put("max_tool_rounds", json!(3));
    put("max_tokens", json!(4096));
    put("think_level", json!("off"));
    put("video_enabled", json!(false));
    put("expr_idle", json!(true));
    put("expr_interval", json!(10));
    put("breath_idle", json!(true));
    put("anim_fps", json!(30));
    put("live2d_tex", json!(1024));
    put("live2d_fps", json!(30));
    put("permission_mode", json!("approve"));
    put("write_roots", json!([]));
    put("command_timeout", json!(60));
    put("mcp_servers", json!({}));
    put("language", json!("zh"));
    put("tts_engine", json!("edge"));
    put("tts_voice", json!("zh-CN-XiaoxiaoNeural"));
    put("tts_offline_voice", json!("standard"));
    put("desktop_awareness_enabled", json!(true));
    put("running_apps_enabled", json!(true));
    put("activity_collection_enabled", json!(true));
    put("activity_retention_days", json!(7));
    put("llm_budget_per_minute", json!(15));
    put("llm_budget_per_day", json!(450));
    put("llm_background_budget_per_day", json!(50));
    put("llm_user_reserve_per_day", json!(50));
    let _ = repo_root;
    m
}

pub fn provider_model(provider: &str) -> &'static str {
    match provider {
        "deepseek" => "deepseek-flash",
        "anthropic" => "claude-sonnet-5-5",
        "openai" => "gpt-6.2-sol",
        _ => "deepseek-flash",
    }
}

pub fn provider_base(provider: &str) -> &'static str {
    match provider {
        "deepseek" => "https://api.deepseek.com",
        "anthropic" => "https://api.anthropic.com",
        "openai" => "https://api.openai.com/v1",
        _ => "",
    }
}

pub fn resolve_config(cfg: &mut Map<String, Value>, repo_root: &Path) {
    let provider = cfg
        .get("provider")
        .and_then(|v| v.as_str())
        .unwrap_or("anthropic")
        .to_string();
    if cfg.get("model").and_then(|v| v.as_str()).unwrap_or("").is_empty() {
        cfg.insert("model".into(), json!(provider_model(&provider)));
    }
    let roots_empty = cfg
        .get("write_roots")
        .and_then(|v| v.as_array())
        .map(|a| a.is_empty())
        .unwrap_or(true);
    if roots_empty {
        cfg.insert(
            "write_roots".into(),
            json!([repo_root.to_string_lossy().to_string()]),
        );
    }
    if !matches!(
        cfg.get("language").and_then(|v| v.as_str()),
        Some("zh") | Some("en")
    ) {
        cfg.insert("language".into(), json!("zh"));
    }
    // 语音选择非法值落默认（与 voice::TtsSelection::from_strs 同口径）
    let sel = super::super::voice::TtsSelection::from_strs(
        cfg.get("tts_engine").and_then(|v| v.as_str()).unwrap_or(""),
        cfg.get("tts_voice").and_then(|v| v.as_str()).unwrap_or(""),
        cfg.get("tts_offline_voice").and_then(|v| v.as_str()).unwrap_or(""),
    );
    cfg.insert("tts_engine".into(), json!(sel.engine));
    cfg.insert("tts_voice".into(), json!(sel.voice));
    cfg.insert("tts_offline_voice".into(), json!(sel.offline));
    if cfg
        .get("base_url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .is_empty()
    {
        cfg.insert("base_url".into(), json!(provider_base(&provider)));
    }
}

pub fn load_config(paths: &Paths) -> Map<String, Value> {
    let mut cfg = config_defaults(&paths.repo_root);
    let mut file_obj: Option<Map<String, Value>> = None;
    if let Ok(text) = std::fs::read_to_string(&paths.config_path) {
        // PowerShell/记事本写出的 config 带 UTF-8 BOM，serde_json 不认，
        // 不剥会整份配置静默失效（实测日常版中招）。
        let text = text.trim_start_matches('\u{feff}');
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(text) {
            file_obj = Some(obj.clone());
            for (k, v) in obj {
                cfg.insert(k, v);
            }
        }
    }
    // 凭据加密（Windows DPAPI，当前用户绑定）：文件里只存
    // api_key_dpapi 密文，内存里还原为 api_key 供调用方使用。
    // 旧版明文 api_key 首次读到即迁移：加密落盘并清除明文。
    let plain = cfg_str(&cfg, "api_key").to_string();
    if !plain.is_empty() {
        if let Some(blob) = dpapi_protect_b64(&plain) {
            if let Some(mut obj) = file_obj {
                obj.insert("api_key".into(), json!(""));
                obj.insert("api_key_dpapi".into(), json!(blob));
                let r = write_config_obj(paths, &obj);
                let _ = std::fs::write(
                    paths.agent_dir.join("dpapi_migration.log"),
                    format!("migrated={} err={:?}\n", r.is_ok(), r.err()),
                );
            }
            cfg.insert("api_key_dpapi".into(), json!(blob));
        }
    } else {
        let blob = cfg_str(&cfg, "api_key_dpapi").to_string();
        if !blob.is_empty() {
            if let Some(key) = dpapi_unprotect_b64(&blob) {
                cfg.insert("api_key".into(), json!(key));
            }
        }
    }
    resolve_config(&mut cfg, &paths.repo_root);
    cfg
}

fn write_config_obj(paths: &Paths, obj: &Map<String, Value>) -> Result<(), String> {
    std::fs::create_dir_all(&paths.agent_dir).map_err(|e| e.to_string())?;
    let text = serde_json::to_string_pretty(&Value::Object(obj.clone()))
        .map_err(|e| e.to_string())?;
    std::fs::write(&paths.config_path, text).map_err(|e| e.to_string())
}

pub fn save_config(paths: &Paths, cfg: &Map<String, Value>) -> Result<(), String> {
    let mut obj = cfg.clone();
    let plain = cfg_str(&obj, "api_key").to_string();
    if !plain.is_empty() {
        match dpapi_protect_b64(&plain) {
            Some(blob) => {
                obj.insert("api_key".into(), json!(""));
                obj.insert("api_key_dpapi".into(), json!(blob));
            }
            None => {
                // Windows 上加密失败绝不回退明文落盘
                #[cfg(windows)]
                return Err("API key 加密失败，未保存".to_string());
            }
        }
    }
    write_config_obj(paths, &obj)
}

// ---------------------------------------------------------- DPAPI 凭据
// Windows: CryptProtectData（当前用户）加密后 base64 存 config；
// 非 Windows 无 DPAPI，返回 None（开发环境明文，发布目标为 Windows）。
#[cfg(windows)]
mod dpapi {
    use std::ffi::c_void;

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    extern "system" {
        fn CryptProtectData(
            data_in: *const DataBlob,
            descr: *const u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            data_in: *const DataBlob,
            descr: *mut *mut u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
    }

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;
    const ENTROPY: &[u8] = b"core-local-agent api_key v1";

    fn crypt(data: &[u8], protect: bool) -> Option<Vec<u8>> {
        let in_blob = DataBlob {
            cb_data: data.len() as u32,
            pb_data: data.as_ptr() as *mut u8,
        };
        let entropy = DataBlob {
            cb_data: ENTROPY.len() as u32,
            pb_data: ENTROPY.as_ptr() as *mut u8,
        };
        let mut out = DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        };
        let ok = unsafe {
            if protect {
                CryptProtectData(
                    &in_blob,
                    std::ptr::null(),
                    &entropy,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut out,
                )
            } else {
                CryptUnprotectData(
                    &in_blob,
                    std::ptr::null_mut(),
                    &entropy,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut out,
                )
            }
        };
        if ok == 0 || out.pb_data.is_null() {
            return None;
        }
        let bytes = unsafe { std::slice::from_raw_parts(out.pb_data, out.cb_data as usize) }
            .to_vec();
        unsafe { LocalFree(out.pb_data as *mut c_void) };
        Some(bytes)
    }

    pub fn protect(data: &[u8]) -> Option<Vec<u8>> {
        crypt(data, true)
    }
    pub fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
        crypt(data, false)
    }
}

fn b64_encode(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
        out.push(T[(b[0] >> 2) as usize] as char);
        out.push(T[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if c.len() > 1 {
            T[(((b[1] & 15) << 2) | (b[2] >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            T[(b[2] & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let mut vals = Vec::new();
    for ch in s.bytes() {
        let v = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a' + 26,
            b'0'..=b'9' => ch - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b'\n' | b'\r' | b' ' => continue,
            _ => return None,
        };
        vals.push(v);
    }
    let mut out = Vec::new();
    for c in vals.chunks(4) {
        if c.len() < 2 {
            return None;
        }
        out.push((c[0] << 2) | (c[1] >> 4));
        if c.len() > 2 {
            out.push(((c[1] & 15) << 4) | (c[2] >> 2));
        }
        if c.len() > 3 {
            out.push(((c[2] & 3) << 6) | c[3]);
        }
    }
    Some(out)
}

fn dpapi_protect_b64(plain: &str) -> Option<String> {
    #[cfg(windows)]
    {
        dpapi::protect(plain.as_bytes()).map(|b| b64_encode(&b))
    }
    #[cfg(not(windows))]
    {
        let _ = plain;
        None
    }
}

fn dpapi_unprotect_b64(blob: &str) -> Option<String> {
    #[cfg(windows)]
    {
        let raw = b64_decode(blob)?;
        String::from_utf8(dpapi::unprotect(&raw)?).ok()
    }
    #[cfg(not(windows))]
    {
        let _ = blob;
        None
    }
}

pub fn config_ready(cfg: &Map<String, Value>) -> bool {
    ["api_key", "model", "base_url"].iter().all(|k| {
        cfg.get(*k)
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false)
    })
}

pub fn cfg_str<'a>(cfg: &'a Map<String, Value>, key: &str) -> &'a str {
    cfg.get(key).and_then(|v| v.as_str()).unwrap_or("")
}

pub fn cfg_i64(cfg: &Map<String, Value>, key: &str, default: i64) -> i64 {
    cfg.get(key).and_then(|v| v.as_i64()).unwrap_or(default)
}

// ---------------------------------------------------------------- budget
static BUDGET_LOCK: Mutex<()> = Mutex::new(());

fn budget_limits(cfg: &Map<String, Value>) -> (i64, i64, i64, i64) {
    (
        cfg_i64(cfg, "llm_budget_per_minute", 15).max(1),
        cfg_i64(cfg, "llm_budget_per_day", 450).max(1),
        cfg_i64(cfg, "llm_background_budget_per_day", 50).max(0),
        cfg_i64(cfg, "llm_user_reserve_per_day", 50).max(0),
    )
}

fn budget_path(paths: &Paths) -> PathBuf {
    paths.agent_dir.join("llm_budget.json")
}

fn budget_load(paths: &Paths) -> Map<String, Value> {
    let mut data = std::fs::read_to_string(budget_path(paths))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    data.entry("requests".to_string()).or_insert_with(|| json!([]));
    data.entry("cooldown_until".to_string()).or_insert_with(|| json!(0));
    data.entry("cooldown_kind".to_string()).or_insert_with(|| json!(""));
    data
}

fn budget_save(paths: &Paths, data: &Map<String, Value>) {
    let _ = std::fs::create_dir_all(&paths.agent_dir);
    let tmp = paths.agent_dir.join("llm_budget.json.tmp");
    if let Ok(text) = serde_json::to_string_pretty(&Value::Object(data.clone())) {
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, budget_path(paths));
        }
    }
}

fn budget_prune(data: &mut Map<String, Value>, now: f64) {
    let cutoff = now - 86400.0;
    let reqs: Vec<Value> = data
        .get("requests")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let ts = item.get("ts")?.as_f64()?;
                    if ts >= cutoff {
                        Some(json!({"ts": ts, "purpose": item.get("purpose").and_then(|p| p.as_str()).unwrap_or("user")}))
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    data.insert("requests".into(), Value::Array(reqs));
    if data
        .get("cooldown_until")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0)
        <= now
    {
        data.insert("cooldown_until".into(), json!(0));
        data.insert("cooldown_kind".into(), json!(""));
    }
}

fn budget_snapshot_inner(
    paths: &Paths,
    cfg: &Map<String, Value>,
    now: f64,
) -> Value {
    let (minute, day, bg, reserve) = budget_limits(cfg);
    let mut data = budget_load(paths);
    budget_prune(&mut data, now);
    budget_save(paths, &data);
    let reqs = data
        .get("requests")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let minute_used = reqs
        .iter()
        .filter(|r| r["ts"].as_f64().unwrap_or(0.0) >= now - 60.0)
        .count();
    let bg_used = reqs
        .iter()
        .filter(|r| r["purpose"].as_str() == Some("background"))
        .count();
    let cooldown = data
        .get("cooldown_until")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    json!({
        "minute_used": minute_used,
        "minute_limit": minute,
        "day_used": reqs.len(),
        "day_limit": day,
        "background_used": bg_used,
        "background_limit": bg,
        "reserve": reserve,
        "cooldown_until": cooldown,
        "cooldown_kind": data.get("cooldown_kind").and_then(|v| v.as_str()).unwrap_or(""),
        "next_retry_at": if cooldown > now { json!(cooldown) } else { Value::Null },
    })
}

pub fn budget_snapshot(paths: &Paths, cfg: &Map<String, Value>) -> Value {
    let _g = BUDGET_LOCK.lock().unwrap();
    budget_snapshot_inner(paths, cfg, now_ts())
}

/// 返回 (allowed, reason, snapshot)，与 Python check_and_record 一致。
pub fn budget_check_and_record(
    paths: &Paths,
    cfg: &Map<String, Value>,
    purpose: &str,
) -> (bool, String, Value) {
    let now = now_ts();
    let purpose = if purpose == "background" {
        "background"
    } else {
        "user"
    };
    let (minute, day, bg, reserve) = budget_limits(cfg);
    let _g = BUDGET_LOCK.lock().unwrap();
    let mut data = budget_load(paths);
    budget_prune(&mut data, now);
    let reqs = data
        .get("requests")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let minute_reqs: Vec<f64> = reqs
        .iter()
        .map(|r| r["ts"].as_f64().unwrap_or(0.0))
        .filter(|ts| *ts >= now - 60.0)
        .collect();
    let bg_used = reqs
        .iter()
        .filter(|r| r["purpose"].as_str() == Some("background"))
        .count() as i64;
    let cooldown = data
        .get("cooldown_until")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let mut reason = "";
    if cooldown > now {
        reason = "cooldown";
    } else if minute_reqs.len() as i64 >= minute {
        reason = "minute_budget";
        let until = minute_reqs.iter().cloned().fold(f64::INFINITY, f64::min) + 60.0;
        data.insert("cooldown_until".into(), json!(until));
        data.insert("cooldown_kind".into(), json!(reason));
    } else if reqs.len() as i64 >= day {
        reason = "daily_budget";
        let until = reqs
            .iter()
            .map(|r| r["ts"].as_f64().unwrap_or(now))
            .fold(f64::INFINITY, f64::min)
            + 86400.0;
        data.insert(
            "cooldown_until".into(),
            json!(if reqs.is_empty() { now + 3600.0 } else { until }),
        );
        data.insert("cooldown_kind".into(), json!(reason));
    } else if purpose == "background"
        && (bg_used >= bg || reqs.len() as i64 >= (day - reserve).max(0))
    {
        reason = "background_budget";
    }
    if !reason.is_empty() {
        budget_save(paths, &data);
        return (false, reason.into(), budget_snapshot_inner(paths, cfg, now));
    }
    let mut reqs = reqs;
    reqs.push(json!({"ts": now, "purpose": purpose}));
    data.insert("requests".into(), Value::Array(reqs));
    budget_save(paths, &data);
    (true, String::new(), budget_snapshot_inner(paths, cfg, now))
}

pub fn budget_set_cooldown(paths: &Paths, seconds: f64, kind: &str) -> f64 {
    let now = now_ts();
    let until = now + seconds.max(0.0);
    let _g = BUDGET_LOCK.lock().unwrap();
    let mut data = budget_load(paths);
    budget_prune(&mut data, now);
    if until
        > data
            .get("cooldown_until")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
    {
        data.insert("cooldown_until".into(), json!(until));
        data.insert("cooldown_kind".into(), json!(kind));
        budget_save(paths, &data);
    }
    until
}

// ---------------------------------------------------------------- candidates
pub const CATEGORIES: [&str; 5] = ["工作类", "游戏类", "用户兴趣类", "日常类", "其他"];
const ALLOWED_TARGETS: [&str; 4] = ["MEMORY.md", "profile.md", "projects.md", "machine.md"];
static CAND_LOCK: Mutex<()> = Mutex::new(());

pub fn normalize_category(category: Option<&str>) -> String {
    let c = category.unwrap_or("").trim();
    if CATEGORIES.contains(&c) {
        c.to_string()
    } else {
        "其他".to_string()
    }
}

fn candidate_path(paths: &Paths) -> PathBuf {
    paths.memory_dir.join("待审核").join("candidates.jsonl")
}

pub fn candidates_add(
    paths: &Paths,
    target: &str,
    text: &str,
    source: &str,
    evidence: &str,
    category: Option<&str>,
) -> Option<Value> {
    let mut target = target.replace('\\', "/").trim().to_string();
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if !ALLOWED_TARGETS.contains(&target.as_str())
        && !(target.starts_with("daily/") && target.ends_with(".md"))
    {
        target = "MEMORY.md".into();
    }
    let rec = json!({
        "id": format!("{:012x}", rand::random::<u64>() & 0xffff_ffff_ffff),
        "ts": now_str(),
        "target": target,
        "text": truncate_chars(text, 2000),
        "source": truncate_chars(if source.is_empty() { "未知来源" } else { source }, 200),
        "evidence": truncate_chars(evidence, 500),
        "category": normalize_category(category),
    });
    let _g = CAND_LOCK.lock().unwrap();
    let path = candidate_path(paths);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(f, "{}", rec);
    }
    Some(rec)
}

pub fn candidates_list(paths: &Paths) -> Vec<Value> {
    let mut out = Vec::new();
    if let Ok(text) = std::fs::read_to_string(candidate_path(paths)) {
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Ok(mut rec) = serde_json::from_str::<Value>(line) {
                if rec.is_object() {
                    let cat = normalize_category(
                        rec.get("category").and_then(|v| v.as_str()),
                    );
                    rec["category"] = json!(cat);
                    out.push(rec);
                }
            }
        }
    }
    out
}

fn candidates_rewrite(paths: &Paths, records: &[Value]) {
    let _g = CAND_LOCK.lock().unwrap();
    let path = candidate_path(paths);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("jsonl.tmp");
    let mut body = String::new();
    for r in records {
        body.push_str(&r.to_string());
        body.push('\n');
    }
    if std::fs::write(&tmp, body).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

pub fn candidates_confirm(paths: &Paths, cid: &str) -> (bool, String) {
    let records = candidates_list(paths);
    let rec = match records.iter().find(|r| r["id"].as_str() == Some(cid)) {
        Some(r) => r.clone(),
        None => return (false, "候选不存在（可能已处理）".into()),
    };
    let target = rec["target"]
        .as_str()
        .unwrap_or("MEMORY.md")
        .replace('\\', "/");
    // 目标必须落在记忆目录内（防 ../ 穿越，与 Python realpath 校验等价）
    let root = policy::norm(&paths.memory_dir.to_string_lossy());
    let joined = paths.memory_dir.join(&target);
    let joined_norm = policy::norm(&joined.to_string_lossy());
    if !(joined_norm == root || joined_norm.starts_with(&format!("{root}/")))
        || target.contains("..")
    {
        return (false, "目标路径不合法，已拒绝".into());
    }
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let is_new = !joined.exists()
        || std::fs::metadata(&joined).map(|m| m.len() == 0).unwrap_or(true);
    if let Some(dir) = joined.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&joined)
    {
        Ok(mut f) => {
            if target.starts_with("daily/") && is_new {
                let _ = writeln!(f, "# {today}");
            }
            let _ = writeln!(
                f,
                "\n- [{}] {}",
                today,
                rec["text"].as_str().unwrap_or("").trim()
            );
        }
        Err(e) => return (false, format!("写入正式记忆失败: {e}")),
    }
    let kept: Vec<Value> = records
        .into_iter()
        .filter(|r| r["id"].as_str() != Some(cid))
        .collect();
    candidates_rewrite(paths, &kept);
    (true, format!("已写入 {target}"))
}

pub fn candidates_discard(paths: &Paths, cid: &str) -> (bool, String) {
    let records = candidates_list(paths);
    let kept: Vec<Value> = records
        .iter()
        .filter(|r| r["id"].as_str() != Some(cid))
        .cloned()
        .collect();
    if kept.len() == records.len() {
        return (false, "候选不存在（可能已处理）".into());
    }
    candidates_rewrite(paths, &kept);
    (true, "已删除候选".into())
}

// ---------------------------------------------------------------- session
#[cfg(windows)]
fn boot_epoch() -> f64 {
    extern "system" {
        fn GetTickCount64() -> u64;
    }
    let uptime_ms = unsafe { GetTickCount64() };
    now_ts() - uptime_ms as f64 / 1000.0
}
#[cfg(not(windows))]
fn boot_epoch() -> f64 {
    now_ts()
}

pub fn boot_id() -> String {
    fmt_local(boot_epoch(), "%Y%m%d_%H%M")
}

// Windows BootId is stable across process restarts, including rapid OS reboots.
#[cfg(windows)]
fn os_boot_id() -> Option<u32> {
    #[link(name="advapi32")]
    extern "system" {
        fn RegGetValueW(key: isize, sub: *const u16, name: *const u16, flags: u32,
            ty: *mut u32, data: *mut u32, len: *mut u32) -> i32;
    }
    let sub: Vec<u16> = r"SYSTEM\CurrentControlSet\Control\Session Manager\Memory Management\PrefetchParameters".encode_utf16().chain([0]).collect();
    let name: Vec<u16> = "BootId".encode_utf16().chain([0]).collect();
    let mut value = 0u32;
    let mut len = 4u32;
    let rc = unsafe { RegGetValueW(0x80000002u32 as i32 as isize, sub.as_ptr(), name.as_ptr(),
        0x10, std::ptr::null_mut(), &mut value, &mut len) };
    (rc == 0 && len == 4).then_some(value)
}
#[cfg(not(windows))]
fn os_boot_id() -> Option<u32> { None }

#[cfg(test)]
pub fn boot_session_id_at(paths: &Paths, epoch: f64) -> String {
    session_for_boot(paths, epoch, None)
}
fn session_for_boot(paths: &Paths, epoch: f64, boot: Option<u32>) -> String {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut id = format!("{}_{:010}", fmt_local(epoch, "%Y%m%d_%H%M%S"), boot.unwrap_or_default());
    let marker = paths.agent_dir.join("boot_session.json");
    if let Ok(text) = std::fs::read_to_string(&marker) {
        if let Ok(v) = serde_json::from_str::<Value>(&text) {
            let stored_epoch = v.get("boot_epoch").and_then(|x| x.as_f64());
            let stored_id = v
                .get("session_id")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            if let Some(se) = stored_epoch {
                let old = v["boot_id"].as_u64();
                let same = match (old, boot) {
                    (Some(a), Some(b)) => a == u64::from(b),
                    _ => (epoch - se).abs() < 3.0,
                };
                if same && !stored_id.is_empty() {
                    if old.is_some() || boot.is_none() { return stored_id; }
                    id = stored_id; // adopt pre-upgrade session only on this boot
                }
            }
        }
    }
    let _ = std::fs::create_dir_all(&paths.agent_dir);
    let _ = std::fs::write(
        &marker,
        json!({"boot_epoch": epoch, "session_id": id, "boot_id": boot}).to_string(),
    );
    id
}

pub fn boot_session_id(paths: &Paths) -> String {
    session_for_boot(paths, boot_epoch(), os_boot_id())
}

fn sessions_dir(paths: &Paths) -> PathBuf {
    paths.agent_dir.join("sessions")
}

fn current_session_path(paths: &Paths) -> PathBuf {
    sessions_dir(paths).join(format!("{}.jsonl", boot_session_id(paths)))
}

fn migrate_legacy(paths: &Paths) {
    let legacy = paths.agent_dir.join("history.jsonl");
    if legacy.is_file() {
        let _ = std::fs::create_dir_all(sessions_dir(paths));
        let dst = sessions_dir(paths).join("legacy.jsonl");
        if !dst.exists() {
            let _ = std::fs::rename(&legacy, &dst);
        } else {
            let _ = std::fs::remove_file(&legacy);
        }
    }
}

pub fn session_append_turn(paths: &Paths, q: &str, a: &str) {
    append_with_progress(paths, q, a, "")
}

pub fn append_with_progress(paths: &Paths, q: &str, a: &str, progress: &str) {
    append_task(paths,q,a,progress,None)
}

pub fn last_output(paths:&Paths)->Option<String>{
    let records=read_session(&current_session_path(paths));
    records.iter().rev().take(8).find_map(|v| v["last_output"].as_str().map(String::from))
}

pub fn append_task(paths:&Paths,q:&str,a:&str,progress:&str,output:Option<&str>){
    migrate_legacy(paths);
    let _ = std::fs::create_dir_all(sessions_dir(paths));
    let rec = json!({"ts": now_str(), "q": q, "a": a, "progress": truncate_chars(progress, 1400),"last_output":output.map(policy::redact)});
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(current_session_path(paths))
    {
        let _ = writeln!(f, "{}", rec);
    }
}

fn read_session(path: &Path) -> Vec<Value> {
    let mut out = Vec::new();
    if let Ok(text) = std::fs::read_to_string(path) {
        for line in text.lines() {
            if let Ok(v) = serde_json::from_str::<Value>(line) {
                out.push(v);
            }
        }
    }
    out
}

// Keep UI history separate from the model's bounded execution trace.
pub fn agent_messages(paths: &Paths) -> Vec<Value> {
    let records = read_session(&current_session_path(paths));
    let mut turns = Vec::new();
    let mut remaining = 24000usize;
    for rec in records.iter().rev().take(40) {
        let q = truncate_chars(rec["q"].as_str().unwrap_or(""), 6000);
        let mut a = truncate_chars(rec["a"].as_str().unwrap_or(""), 4000);
        if let Some(p) = rec["progress"].as_str().filter(|s| !s.is_empty()) {
            a.push_str("\n[本次开机执行记录，仅作参考] ");
            a.push_str(&truncate_chars(p, 1400));
        }
        let cost = q.chars().count() + a.chars().count();
        if cost > remaining { break; }
        remaining -= cost;
        turns.push([json!({"role":"user","content":q}),json!({"role":"assistant","content":a})]);
    }
    turns.into_iter().rev().flatten().collect()
}

pub fn session_current_messages(paths: &Paths) -> Vec<Value> {
    let records = read_session(&current_session_path(paths));
    let start = records.len().saturating_sub(20);
    let mut msgs = Vec::new();
    for r in &records[start..] {
        if let Some(q) = r.get("q").and_then(|v| v.as_str()) {
            if !q.is_empty() {
                msgs.push(json!({"role": "user", "content": truncate_chars(q, 2000)}));
            }
        }
        if let Some(a) = r.get("a").and_then(|v| v.as_str()) {
            if !a.is_empty() {
                msgs.push(json!({"role": "assistant", "content": truncate_chars(a, 2000)}));
            }
        }
    }
    msgs
}

/// 对话记录按日期分组：今日 / 昨日 / 两天之前（更早全部归第三组）。
/// 数据来自 sessions/*.jsonl 每条记录的 ts；无 ts 时用会话文件名日期，
/// legacy 归两天之前。每组最多回最近 200 条消息，不改动存档本身。
pub fn session_grouped_messages(paths: &Paths) -> Value {
    migrate_legacy(paths);
    let today = chrono::Local::now().date_naive();
    let yesterday = today - chrono::Duration::days(1);
    let mut groups: std::collections::BTreeMap<&str, Vec<Value>> =
        [("today", Vec::new()), ("yesterday", Vec::new()), ("earlier", Vec::new())]
            .into_iter()
            .collect();
    let mut names: Vec<String> = std::fs::read_dir(sessions_dir(paths))
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| n.ends_with(".jsonl"))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    for name in &names {
        let file_date = chrono::NaiveDate::parse_from_str(
            name.get(..8).unwrap_or(""),
            "%Y%m%d",
        )
        .ok();
        for r in read_session(&sessions_dir(paths).join(name)) {
            let ts = r.get("ts").and_then(|v| v.as_str()).unwrap_or("");
            let date = chrono::NaiveDate::parse_from_str(ts.get(..10).unwrap_or(""), "%Y-%m-%d")
                .ok()
                .or(file_date);
            let key = match date {
                Some(d) if d == today => "today",
                Some(d) if d == yesterday => "yesterday",
                _ => "earlier",
            };
            let date_str = date.map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default();
            for (field, role) in [("q", "user"), ("a", "assistant")] {
                if let Some(text) = r.get(field).and_then(|v| v.as_str()) {
                    if !text.is_empty() {
                        groups.get_mut(key).unwrap().push(json!({
                            "role": role,
                            "content": truncate_chars(text, 2000),
                            "ts": ts,
                            "date": date_str,
                        }));
                    }
                }
            }
        }
    }
    let mut out = serde_json::Map::new();
    for (key, msgs) in groups {
        let start = msgs.len().saturating_sub(200);
        out.insert(key.to_string(), Value::Array(msgs[start..].to_vec()));
    }
    Value::Object(out)
}

/// [(session_id, records)]，当前会话置顶，其余名字倒序。
pub fn session_list(paths: &Paths) -> Vec<(String, Vec<Value>)> {
    migrate_legacy(paths);
    let cur = format!("{}.jsonl", boot_session_id(paths));
    let mut names: Vec<String> = std::fs::read_dir(sessions_dir(paths))
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| n.ends_with(".jsonl"))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    let mut rest: Vec<String> = names.iter().filter(|n| **n != cur).cloned().collect();
    rest.sort_by(|a, b| b.cmp(a));
    let mut ordered = Vec::new();
    if names.contains(&cur) {
        ordered.push(cur.clone());
    }
    ordered.extend(rest);
    ordered
        .into_iter()
        .map(|name| {
            let records = read_session(&sessions_dir(paths).join(&name));
            (name.trim_end_matches(".jsonl").to_string(), records)
        })
        .collect()
}

pub fn session_label(paths: &Paths, sid: &str) -> String {
    if sid == boot_session_id(paths) {
        return "本次开机".into();
    }
    if sid == "legacy" {
        return "更早的历史".into();
    }
    chrono::NaiveDateTime::parse_from_str(sid.get(..13).unwrap_or(sid), "%Y%m%d_%H%M")
        .map(|dt| dt.format("%m月%d日 %H:%M 开机").to_string())
        .unwrap_or_else(|_| sid.to_string())
}

// ---------------------------------------------------------------- privacy
pub const RETENTION_TEXT: &str = "窗口活动保留 7 天；审计日志单文件 5MB 轮转、最多保留 5 份且不超过 30 天；会话与正式记忆保留到你手动删除。上传模型前会脱敏常见密钥格式。";

fn pause_file(paths: &Paths) -> PathBuf {
    paths.perception_dir.join("collection_paused")
}

pub fn collection_enabled(paths: &Paths, cfg: Option<&Map<String, Value>>) -> bool {
    if let Some(cfg) = cfg {
        if cfg.get("activity_collection_enabled") == Some(&json!(false)) {
            return false;
        }
    }
    !pause_file(paths).exists()
}

pub fn set_collection_enabled(paths: &Paths, enabled: bool) -> bool {
    let _ = std::fs::create_dir_all(&paths.perception_dir);
    if enabled {
        let _ = std::fs::remove_file(pause_file(paths));
    } else {
        let _ = std::fs::write(pause_file(paths), "paused\n");
    }
    collection_enabled(paths, None)
}

pub fn delete_recent_activity(paths: &Paths) -> Vec<String> {
    let mut removed = Vec::new();
    let mut targets: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&paths.perception_dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if (name.starts_with("focus-") || name.starts_with("selftest-"))
                && name.ends_with(".jsonl")
            {
                targets.push(e.path());
            }
        }
    }
    targets.push(paths.agent_dir.join("context_state.json"));
    targets.sort();
    targets.dedup();
    for p in targets {
        if p.is_file() && std::fs::remove_file(&p).is_ok() {
            removed.push(p.to_string_lossy().to_string());
        }
    }
    removed
}

// ---------------------------------------------------------------- context
#[derive(Clone)]
struct FocusRow {
    t: f64,
    time: String,
    proc: String,
    title: String,
}

fn read_focus(paths: &Paths, since_ep: f64) -> (Vec<FocusRow>, Option<String>) {
    let dir = &paths.perception_dir;
    if !dir.is_dir() {
        return (Vec::new(), Some(format!("未找到焦点日志（{}）", dir.display())));
    }
    let floor = fmt_local(since_ep - 86400.0, "%Y-%m-%d");
    let mut files: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with("focus-") && name.ends_with(".jsonl") && name.len() == 22 {
                let date = &name[6..16];
                if date >= floor.as_str() {
                    files.push(e.path());
                }
            }
        }
    }
    files.sort_by(|a, b| b.cmp(a));
    let legacy = dir.join("focus.jsonl");
    if legacy.exists() {
        files.push(legacy);
    }
    if files.is_empty() {
        return (Vec::new(), Some(format!("未找到焦点日志（{}）", dir.display())));
    }
    let mut out = Vec::new();
    for p in files {
        if let Ok(text) = std::fs::read_to_string(&p) {
            for line in text.lines() {
                if let Ok(r) = serde_json::from_str::<Value>(line) {
                    let ev = r.get("ev").and_then(|v| v.as_str()).unwrap_or("");
                    if !matches!(ev, "focus" | "title" | "start") {
                        continue;
                    }
                    let t = r.get("t").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    out.push(FocusRow {
                        t,
                        time: fmt_local(t, "%Y-%m-%d %H:%M:%S"),
                        proc: r
                            .get("proc")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        title: r
                            .get("title")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    });
                }
            }
        }
    }
    out.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
    (out, None)
}

fn extract_win_paths(data: &[u8]) -> Vec<String> {
    // 从 .lnk 二进制扫 Windows 路径（UTF-16LE 与 latin-1），与 Python 版同口径
    let re = regex::Regex::new(r"[A-Za-z]:\\[^\x00-\x1f\x22<>|]{2,200}").unwrap();
    let mut found = Vec::new();
    for off in 0..2 {
        let units: Vec<u16> = data[off..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let txt = String::from_utf16_lossy(&units);
        for m in re.find_iter(&txt) {
            found.push(m.as_str().to_string());
        }
    }
    let txt: String = data.iter().map(|b| *b as char).collect();
    for m in re.find_iter(&txt) {
        found.push(m.as_str().to_string());
    }
    found
}

struct RecentRow {
    t: f64,
    time: String,
    name: String,
    target: String,
}

fn read_recent(paths: &Paths) -> Vec<RecentRow> {
    let appdata = std::env::var("APPDATA").unwrap_or_default();
    let dir = PathBuf::from(appdata)
        .join("Microsoft")
        .join("Windows")
        .join("Recent");
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !name.to_lowercase().ends_with(".lnk") {
                continue;
            }
            let p = e.path();
            let t = std::fs::metadata(&p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            let target = std::fs::read(&p)
                .map(|data| {
                    extract_win_paths(&data[..data.len().min(262144)])
                        .into_iter()
                        .map(|s| s.trim().to_string())
                        .max_by_key(|s| s.chars().count())
                        .unwrap_or_default()
                })
                .unwrap_or_default();
            out.push(RecentRow {
                t,
                time: fmt_local(t, "%Y-%m-%d %H:%M:%S"),
                name: name[..name.len() - 4].to_string(),
                target,
            });
        }
    }
    let _ = paths;
    out.sort_by(|a, b| b.t.partial_cmp(&a.t).unwrap_or(std::cmp::Ordering::Equal));
    out
}

struct CodexRow {
    t: f64,
    time: String,
    cwd: String,
    first: String,
}

fn find_key_str(obj: &Value, key: &str, depth: usize) -> Option<String> {
    if depth > 4 {
        return None;
    }
    match obj {
        Value::Object(map) => {
            if let Some(s) = map.get(key).and_then(|v| v.as_str()) {
                return Some(s.to_string());
            }
            map.values().find_map(|v| find_key_str(v, key, depth + 1))
        }
        Value::Array(arr) => arr.iter().find_map(|v| find_key_str(v, key, depth + 1)),
        _ => None,
    }
}

fn read_codex(paths: &Paths) -> Vec<CodexRow> {
    let dir = paths.home.join(".codex").join("sessions");
    let mut out = Vec::new();
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().map(|x| x == "jsonl").unwrap_or(false) {
                    out.push(p);
                }
            }
        }
    }
    let mut files = Vec::new();
    walk(&dir, &mut files);
    let rollout = regex::Regex::new(r"rollout-(\d{4})-(\d{2})-(\d{2})T(\d{2})-(\d{2})-(\d{2})").unwrap();
    for p in files {
        let name = p.file_name().unwrap_or_default().to_string_lossy().to_string();
        let t = if let Some(c) = rollout.captures(&name) {
            let s = format!(
                "{}-{}-{} {}:{}:{}",
                &c[1], &c[2], &c[3], &c[4], &c[5], &c[6]
            );
            chrono::NaiveDateTime::parse_from_str(&s, "%Y-%m-%d %H:%M:%S")
                .ok()
                .and_then(|dt| dt.and_local_timezone(chrono::Local).single())
                .map(|dt| dt.timestamp() as f64)
                .unwrap_or(0.0)
        } else {
            std::fs::metadata(&p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0)
        };
        let (mut cwd, mut first) = (String::new(), String::new());
        if let Ok(text) = std::fs::read_to_string(&p) {
            for (n, line) in text.lines().enumerate() {
                if n > 200 || (!cwd.is_empty() && !first.is_empty()) {
                    break;
                }
                let obj: Value = match serde_json::from_str(line) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                let pl = obj.get("payload");
                if cwd.is_empty() {
                    if let Some(pl) = pl {
                        cwd = pl
                            .get("cwd")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string())
                            .or_else(|| find_key_str(&obj, "cwd", 0))
                            .unwrap_or_default();
                    }
                }
                if first.is_empty() {
                    if let Some(pl) = pl {
                        if pl.get("role").and_then(|v| v.as_str()) == Some("user") {
                            if let Some(items) = pl.get("content").and_then(|v| v.as_array()) {
                                for item in items {
                                    if let Some(txt) =
                                        item.get("text").and_then(|v| v.as_str())
                                    {
                                        let cand = txt.trim();
                                        if cand.chars().count() > 8
                                            && !cand.starts_with('<')
                                            && !cand
                                                .chars()
                                                .take(60)
                                                .collect::<String>()
                                                .contains("environment_context")
                                        {
                                            first = truncate_chars(cand, 160);
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        out.push(CodexRow {
            t,
            time: fmt_local(t, "%Y-%m-%d %H:%M:%S"),
            cwd,
            first,
        });
    }
    out.sort_by(|a, b| b.t.partial_cmp(&a.t).unwrap_or(std::cmp::Ordering::Equal));
    out
}

fn read_ps_history() -> Vec<(f64, String)> {
    let appdata = std::env::var("APPDATA").unwrap_or_default();
    let p = PathBuf::from(appdata)
        .join("Microsoft")
        .join("Windows")
        .join("PowerShell")
        .join("PSReadLine")
        .join("ConsoleHost_history.txt");
    let t = std::fs::metadata(&p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    std::fs::read_to_string(&p)
        .map(|text| {
            text.lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| (t, l.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

fn fmt_dur(sec: f64) -> String {
    let sec = sec.max(0.0) as i64;
    if sec < 60 {
        format!("{sec}秒")
    } else if sec < 3600 {
        format!("{}分", sec / 60)
    } else {
        format!("{}小时{}分", sec / 3600, (sec % 3600) / 60)
    }
}

fn agg_focus(rows: &[FocusRow]) -> Vec<String> {
    agg_focus_n(rows, 8)
}

fn agg_focus_n(rows: &[FocusRow], take: usize) -> Vec<String> {
    let mut tot: HashMap<(String, String), f64> = HashMap::new();
    for (i, r) in rows.iter().enumerate() {
        let dur = rows.get(i + 1).map(|n| n.t - r.t).unwrap_or(0.0);
        let key = (
            truncate_chars(if r.proc.is_empty() { "?" } else { &r.proc }, 24),
            truncate_chars(&r.title.replace('\n', " "), 40),
        );
        *tot.entry(key).or_insert(0.0) += dur;
    }
    let mut items: Vec<_> = tot.into_iter().collect();
    items.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    items
        .into_iter()
        .take(take)
        .map(|(k, v)| format!("- {} | {}  累计 {}", k.0, k.1, fmt_dur(v)))
        .collect()
}

/// 长周期按天分段聚合（P0 七天追踪）：每天 top5，日期升序。
fn agg_focus_by_day(rows: &[FocusRow]) -> Vec<String> {
    let mut days: Vec<(String, Vec<FocusRow>)> = Vec::new();
    for r in rows {
        let day = fmt_local(r.t, "%Y-%m-%d");
        match days.iter_mut().find(|(d, _)| *d == day) {
            Some((_, v)) => v.push(r.clone()),
            None => days.push((day, vec![r.clone()])),
        }
    }
    days.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = Vec::new();
    for (day, day_rows) in &days {
        out.push(format!("#### {day}"));
        let lines = agg_focus_n(day_rows, 5);
        if lines.is_empty() {
            out.push("- 无窗口切换记录".into());
        } else {
            out.extend(lines);
        }
    }
    out
}

/// 活动聚合概览（提炼用）：top 应用与窗口标题累计时长。
pub fn activity_digest(paths: &Paths, cfg: &Map<String, Value>, days: f64) -> String {
    if !collection_enabled(paths, Some(cfg)) {
        return "（活动采集已暂停）".into();
    }
    let since = (now_ts() - days * 86400.0).max(if days<1.0 {boot_epoch()} else {0.0});
    let (rows, _) = read_focus(paths, since);
    let lines = agg_focus(&rows);
    if lines.is_empty() {
        "（无活动记录）".into()
    } else {
        policy::redact(&lines.join("\n"))
    }
}

/// 最近活动一句话（主 UI 屏幕感知条用）：最新焦点窗口标题，采集暂停/无记录返回空。
pub fn latest_activity(paths: &Paths, cfg: &Map<String, Value>) -> String {
    if !collection_enabled(paths, Some(cfg)) {
        return String::new();
    }
    let (rows, _) = read_focus(paths, now_ts() - 86400.0);
    // 感知栏报用户在用的应用，不报 Core 自己抢焦点的窗口
    match rows.iter().rev().find(|r| r.proc != "core.exe" && r.t>=boot_epoch()) {
        Some(r) => {
            let title = truncate_chars(&r.title.replace('\n', " "), 48);
            let text = if title.trim().is_empty() {
                truncate_chars(&r.proc, 48)
            } else if r.proc.is_empty() {
                title
            } else {
                format!("{} · {}", truncate_chars(&r.proc, 20), title)
            };
            policy::redact(&text)
        }
        None => String::new(),
    }
}

/// 增量活动上下文；返回 (文本, 待提交游标)。模型成功后 commit_cursor。
pub fn build_context(paths:&Paths,cfg:&Map<String,Value>,minutes:i64)->(String,f64) {
    context_since(paths,cfg,minutes,0.0)
}
pub fn boot_context(paths:&Paths,cfg:&Map<String,Value>,minutes:i64)->(String,f64) {
    context_since(paths,cfg,minutes,boot_epoch())
}
fn context_since(
    paths: &Paths,
    cfg: &Map<String, Value>,
    minutes: i64,
    floor:f64,
) -> (String, f64) {
    if !collection_enabled(paths, Some(cfg)) {
        return (
            "## 本机活动上下文\n- 活动采集已暂停，未读取窗口、文件或命令记录。".into(),
            0.0,
        );
    }
    let now = now_ts();
    let since_ep = (now - minutes as f64 * 60.0).max(floor);
    let day_start = {
        let today = chrono::Local::now().date_naive();
        today
            .and_hms_opt(0, 0, 0)
            .and_then(|dt| dt.and_local_timezone(chrono::Local).single())
            .map(|dt| dt.timestamp() as f64)
            .unwrap_or(now)
    };
    let state_path = paths.agent_dir.join("context_state.json");
    let last_ep = std::fs::read_to_string(&state_path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get("last_ep").and_then(|x| x.as_f64()))
        .unwrap_or(0.0);
    let mut out: Vec<String> = Vec::new();
    out.push(format!(
        "## 本机活动上下文（截至 {}）",
        fmt_local(now, "%Y-%m-%d %H:%M")
    ));
    let (rows, err) = read_focus(paths, since_ep);
    let rows: Vec<FocusRow> = rows.into_iter().filter(|r| r.t >= since_ep).collect();
    out.push(format!("\n### 最近 {minutes} 分钟活动概览（聚合）"));
    let agg = agg_focus(&rows);
    if agg.is_empty() {
        out.push(format!(
            "- 没有窗口切换记录{}",
            err.map(|e| format!("（{e}）")).unwrap_or_default()
        ));
    } else {
        out.extend(agg);
    }
    if minutes > 1440 {
        out.push(format!(
            "\n### 按天分段活动（最近 {} 天，每天 top5）",
            (minutes + 1439) / 1440
        ));
        let by_day = agg_focus_by_day(&rows);
        if by_day.is_empty() {
            out.push("- 无窗口切换记录".into());
        } else {
            out.extend(by_day);
        }
    }
    out.push("\n### 自上次对话以来的新窗口活动".into());
    let new: Vec<&FocusRow> = rows.iter().filter(|r| r.t > last_ep).collect();
    if new.is_empty() {
        out.push("- 无新增".into());
    } else {
        for (idx, r) in new.iter().enumerate() {
            if idx + 20 < new.len() {
                continue;
            }
            let pos = rows.iter().position(|x| x.t == r.t && x.title == r.title);
            let (dur, open) = match pos.and_then(|p| rows.get(p + 1)) {
                Some(n) => (n.t - r.t, false),
                None => (0.0, true),
            };
            let tail = if open {
                "（当前停留）".to_string()
            } else {
                format!("（停留 {}）", fmt_dur(dur))
            };
            out.push(format!(
                "- {}  {} | {}  {}",
                r.time.get(11..).unwrap_or(""),
                truncate_chars(if r.proc.is_empty() { "?" } else { &r.proc }, 24),
                truncate_chars(&r.title.replace('\n', " "), 60),
                tail
            ));
        }
    }
    let rec: Vec<RecentRow> = read_recent(paths)
        .into_iter()
        .filter(|r| r.t >= day_start.max(floor))
        .collect();
    let new_rec: Vec<&RecentRow> = rec.iter().filter(|r| r.t > last_ep).collect();
    out.push(format!(
        "\n### 今天打开过的文件（共 {} 个，下列为新增）",
        rec.len()
    ));
    if new_rec.is_empty() {
        out.push("- 无新增".into());
    } else {
        for r in new_rec.iter().take(10) {
            let label = if r.target.is_empty() { &r.name } else { &r.target };
            out.push(format!(
                "- {}  {}",
                r.time.get(11..).unwrap_or(""),
                truncate_chars(label, 90)
            ));
        }
    }
    let cx: Vec<CodexRow> = read_codex(paths)
        .into_iter()
        .filter(|r| r.t >= day_start.max(floor))
        .collect();
    let new_cx: Vec<&CodexRow> = cx.iter().filter(|r| r.t > last_ep).collect();
    out.push(format!(
        "\n### 今天的 Codex 会话（共 {} 个，下列为新增）",
        cx.len()
    ));
    if new_cx.is_empty() {
        out.push("- 无新增".into());
    } else {
        for r in new_cx.iter().take(5) {
            let cwd_tail: String = r
                .cwd
                .chars()
                .skip(r.cwd.chars().count().saturating_sub(40))
                .collect();
            out.push(format!(
                "- {}  {}  {}",
                r.time.get(11..).unwrap_or(""),
                cwd_tail,
                truncate_chars(&r.first, 80)
            ));
        }
    }
    let ps = read_ps_history();
    let has_t = ps.iter().any(|(t, _)| *t > 0.0);
    let new_ps: Vec<&(f64, String)> = if has_t {
        ps.iter().filter(|(t, _)| *t > last_ep.max(floor)).collect()
    } else if last_ep == 0.0 && floor==0.0 {
        ps.iter().rev().take(8).collect::<Vec<_>>().into_iter().rev().collect()
    } else {
        Vec::new()
    };
    out.push("\n### 自上次对话以来的新命令".into());
    if new_ps.is_empty() {
        out.push("- 无新增".into());
    } else {
        for (_, cmd) in new_ps.iter().rev().take(8).collect::<Vec<_>>().into_iter().rev() {
            out.push(format!("- {}", truncate_chars(cmd, 100)));
        }
    }
    (policy::redact(&out.join("\n")), now)
}

pub fn commit_cursor(paths: &Paths, cursor: f64) {
    if cursor > 0.0 {
        let _ = std::fs::create_dir_all(&paths.agent_dir);
        let _ = std::fs::write(
            paths.agent_dir.join("context_state.json"),
            json!({"last_ep": cursor}).to_string(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_paths(tag: &str) -> Paths {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "core-brain-store-{}-{tag}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("repo").join("Core").join("记忆")).unwrap();
        Paths::new(dir.join("home"), dir.join("repo"))
    }

    #[test]
    fn config_defaults_and_resolve() {
        let p = tmp_paths("cfg");
        let cfg = load_config(&p);
        assert_eq!(cfg_str(&cfg, "permission_mode"), "approve");
        assert_eq!(cfg_str(&cfg, "model"), "deepseek-flash");
        assert!(!config_ready(&cfg));
    }

    #[cfg(windows)]
    #[test]
    fn api_key_dpapi_migration_no_plaintext() {
        let p = tmp_paths("dpapi");
        std::fs::create_dir_all(&p.agent_dir).unwrap();
        std::fs::write(
            &p.config_path,
            // 带 BOM（PowerShell 写出）也必须能读并迁移
            format!("\u{feff}{}", json!({"api_key": "sk-test-plaintext", "model": "m", "base_url": "u"})),
        )
        .unwrap();
        let cfg = load_config(&p);
        assert_eq!(cfg_str(&cfg, "api_key"), "sk-test-plaintext");
        let on_disk = std::fs::read_to_string(&p.config_path).unwrap();
        assert!(!on_disk.contains("sk-test-plaintext"), "明文不得留在文件里");
        assert!(on_disk.contains("api_key_dpapi"));
        // 再次加载从密文还原
        let cfg2 = load_config(&p);
        assert_eq!(cfg_str(&cfg2, "api_key"), "sk-test-plaintext");
        // save 也不落明文
        let mut cfg3 = cfg2.clone();
        cfg3.insert("api_key".into(), json!("sk-new-key"));
        save_config(&p, &cfg3).unwrap();
        let on_disk2 = std::fs::read_to_string(&p.config_path).unwrap();
        assert!(!on_disk2.contains("sk-new-key"));
        assert_eq!(cfg_str(&load_config(&p), "api_key"), "sk-new-key");
    }

    #[test]
    fn budget_background_reserve() {
        let p = tmp_paths("budget");
        let mut cfg = load_config(&p);
        cfg.insert("llm_budget_per_minute".into(), json!(100));
        cfg.insert("llm_budget_per_day".into(), json!(10));
        cfg.insert("llm_background_budget_per_day".into(), json!(1));
        cfg.insert("llm_user_reserve_per_day".into(), json!(2));
        assert!(budget_check_and_record(&p, &cfg, "background").0);
        let (ok, reason, _) = budget_check_and_record(&p, &cfg, "background");
        assert!(!ok && reason == "background_budget");
        assert!(budget_check_and_record(&p, &cfg, "user").0);
    }

    #[test]
    fn candidates_category_confirm_discard() {
        let p = tmp_paths("cand");
        let rec = candidates_add(&p, "projects.md", "分类条目", "测试", "", Some("工作类")).unwrap();
        let bad = candidates_add(&p, "projects.md", "非法分类", "测试", "", Some("乱写")).unwrap();
        assert_eq!(bad["category"], "其他");
        let (ok, _) = candidates_confirm(&p, rec["id"].as_str().unwrap());
        assert!(ok);
        let formal = std::fs::read_to_string(p.memory_dir.join("projects.md")).unwrap();
        assert!(formal.contains("分类条目"));
        let (ok, _) = candidates_discard(&p, bad["id"].as_str().unwrap());
        assert!(ok);
        assert!(candidates_list(&p).is_empty());
    }

    #[test]
    fn latest_activity_reads_dated_focus_log() {
        // 回归：focus-YYYY-MM-DD.jsonl 长 22，旧校验 18 把按天日志全滤掉，
        // 感知栏只剩 legacy 旧文件、一个多小时不变。
        let p = tmp_paths("perception");
        std::fs::create_dir_all(&p.perception_dir).unwrap();
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let now = now_ts();
        let line = |t: f64, proc: &str, title: &str| {
            json!({"t": t, "ev": "focus", "proc": proc, "title": title}).to_string()
        };
        std::fs::write(
            p.perception_dir.join(format!("focus-{today}.jsonl")),
            format!("{}\n{}\n{}\n", line(now - 3600.0, "old.exe", "旧"), line(now - 5.0, "chrome.exe", "新页"), line(now - 1.0, "core.exe", "主机智能体")),
        ).unwrap();
        std::fs::write(
            p.perception_dir.join("focus.jsonl"),
            format!("{}\n", line(now - 86400.0, "legacy.exe", "远古")),
        ).unwrap();
        let cfg = load_config(&p);
        assert_eq!(latest_activity(&p, &cfg), "chrome.exe · 新页");
    }

    #[test]
    fn session_grouped_by_date() {
        let p = tmp_paths("sessgrp");
        let dir = sessions_dir(&p);
        std::fs::create_dir_all(&dir).unwrap();
        let today = chrono::Local::now().date_naive();
        let fmt = |d: chrono::NaiveDate| d.format("%Y-%m-%d").to_string();
        let write = |name: &str, ts: &str, q: &str| {
            std::fs::write(
                dir.join(name),
                format!("{{\"ts\":\"{ts} 10:00:00\",\"q\":\"{q}\",\"a\":\"答\"}}\n"),
            )
            .unwrap();
        };
        write("a.jsonl", &fmt(today), "今天问");
        write("b.jsonl", &fmt(today - chrono::Duration::days(1)), "昨天问");
        write("c.jsonl", &fmt(today - chrono::Duration::days(5)), "更早问");
        let g = session_grouped_messages(&p);
        assert_eq!(g["today"].as_array().unwrap().len(), 2);
        assert_eq!(g["today"][0]["content"], "今天问");
        assert_eq!(g["yesterday"][0]["content"], "昨天问");
        assert_eq!(g["earlier"][0]["content"], "更早问");
    }

    #[test]
    fn session_roundtrip() {
        let p = tmp_paths("sess");
        session_append_turn(&p, "你好", "你好呀");
        let msgs = session_current_messages(&p);
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["content"], "你好");
    }

    #[test]
    fn boot_session_new_after_reboot_same_within_boot() {
        // 模拟开机标识变化：同一开机时刻（±时钟微调）沿用会话，
        // 电脑重启后开机时刻跳变 → 新会话，旧对话只进历史分组。
        let p = tmp_paths("bootsess");
        let boot1 = now_ts() - 3600.0;
        let id1 = boot_session_id_at(&p, boot1);
        assert_eq!(boot_session_id_at(&p, boot1 + 0.3), id1);
        assert_eq!(boot_session_id_at(&p, boot1 - 0.2), id1);
        // 本次开机聊一轮，写入 id1 会话文件
        let dir = sessions_dir(&p);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{id1}.jsonl")),
            "{\"ts\":\"2026-12-15 10:00:00\",\"q\":\"上次开机的问题\",\"a\":\"答\"}\n",
        )
        .unwrap();
        // 模拟重启：新开机时刻 = 现在
        let id2 = boot_session_id_at(&p, now_ts());
        assert_ne!(id2, id1);
        // 当前会话为空（不续上下文），历史分组仍能查到旧对话
        assert!(read_session(&dir.join(format!("{id2}.jsonl"))).is_empty());
        let g = session_grouped_messages(&p);
        let all: Vec<String> = ["today", "yesterday", "earlier"]
            .iter()
            .flat_map(|k| g[k].as_array().unwrap().iter())
            .map(|m| m["content"].as_str().unwrap_or("").to_string())
            .collect();
        assert!(all.iter().any(|c| c == "上次开机的问题"));
        // 同一次开机内再重启 Core：仍沿用 id2
        assert_eq!(boot_session_id_at(&p, now_ts() + 0.1), id2);
    }
    #[test]
    fn agg_focus_by_day_segments() {
        let now = now_ts();
        let mut rows = Vec::new();
        for d in 0..7 {
            let t = now - d as f64 * 86400.0 - 3600.0;
            rows.push(FocusRow { t, time: String::new(), proc: "chrome.exe".into(), title: "页".into() });
            rows.push(FocusRow { t: t + 3600.0, time: String::new(), proc: "Code.exe".into(), title: "码".into() });
        }
        rows.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap());
        let text = agg_focus_by_day(&rows).join("\n");
        assert_eq!(text.matches("#### ").count(), 7, "{text}");
        assert!(text.contains("chrome.exe"), "{text}");
    }
}

#[test]
fn fast_reboot_and_same_process_restart() {
    let dir = std::env::temp_dir().join(format!("core-boot-test-{}",std::process::id()));
    let p = Paths::new(dir.clone(),dir.clone());
    let t = now_ts();
    let first = session_for_boot(&p,t,Some(100));
    assert_eq!(first,session_for_boot(&p,t+300.,Some(100)));
    assert_ne!(first,session_for_boot(&p,t+1.,Some(101)));
    append_with_progress(&p,"目标","回答","read_file ok");
    assert!(agent_messages(&p).last().unwrap()["content"].as_str().unwrap().contains("read_file ok"));
    assert!(!session_current_messages(&p).last().unwrap()["content"].as_str().unwrap().contains("read_file ok"));
}
