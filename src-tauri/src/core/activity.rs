//! 窗口活动采集（活动钩子）：`code/perception/focus_hook.py` 的 Rust 等价实现。
//!
//! 用 `SetWinEventHook` 订阅前台切换 / 标题变更 / 窗口创建事件，写入 JSONL。
//! 全程只读，不注入任何进程，不截图，不读取窗口内容——只记录
//! “哪个进程的前台窗口、标题是什么、什么时候”，与 Python 版一致。
//!
//! 存储策略（与 Python 版逐项对应）：
//!   * 按天分文件：`focus-YYYY-MM-DD.jsonl`，跨零点自动切换
//!   * 缓冲写入：攒满 [`BUFFER_RECORDS`] 条或刷盘线程每 [`BUFFER_SECONDS`]
//!     秒落盘一次，避免高频标题事件造成的磁盘 IO 抖动
//!   * 自动清理：启动时与跨零点时，删除超过保留天数（默认 [`KEEP_DAYS`]）
//!     的日志；保留判定与 Python 版相同（`day < today - keep_days` 才删）
//!   * 单实例：命名互斥量 `Local\WBAgentFocusHook`，与 Python 版同名——
//!     迁移过渡期若旧 Python 钩子还在跑，本线程会每 15 秒重试抢锁
//!     （相当于原来 service.py 监督线程的 respawn 角色），旧钩子退出后
//!     自动接管；抢到锁之前不写心跳、不写 pid，避免假装活着
//!   * 心跳：`hook.heartbeat` 每 [`HEARTBEAT_SECONDS`] 秒写一次 epoch 秒，
//!     外部靠它判断钩子是否真的还活着；`hook.pid` 写本进程 pid
//!   * 采集暂停开关：数据目录下存在 `collection_paused` 文件即暂停记录
//!     （与 privacy.py / store.rs 的开关同一文件），写入前检查、2 秒缓存
//!
//! 数据目录：调用方传感知目录，即 `~/.wbagent/perception`
//! （Python 版由 service.py 拉起时不传 `--data-dir`，走默认值
//! `%USERPROFILE%\.wbagent\perception`，等于 config.PERCEPTION_DIR，
//! 也等于 Rust 侧 `Paths::perception_dir`）。集成时在 `core/mod.rs`
//! 加 `pub mod activity;`，启动时调用
//! `activity::spawn_activity_hook(paths.perception_dir.clone())`，
//! 并停掉 service.py 对 focus_hook.py 的拉起（否则旧钩子先占互斥量，
//! 本线程只能等待重试）。
//!
//! 与 Python 版的刻意差异（均不影响读取层格式）：
//!   * 创建事件：Python 版仅 `--selftest` 时订阅 `EVENT_OBJECT_CREATE`，
//!     本实现按任务要求常驻订阅并写 `ev:"create"`（读取层只认
//!     focus/title/start，会忽略 create 行；代价是文件涨得更快）
//!   * Core 自身窗口：Python 版写入层不过滤，靠读取层
//!     （store.rs `latest_activity`）按进程名 `core.exe` 过滤；钩子迁入
//!     Core 进程后，改为写入层按自身 pid 过滤（更精确，不误伤同名程序）
//!   * 跨零点：Python 版先把新一天的第一条追加进缓冲、刷盘时才轮转，
//!     该条会落进昨天的文件；本实现写入前先轮转，新记录进新文件

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::MutexGuard as StdMutexGuard;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use std::collections::HashMap;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::sync::Arc;
#[cfg(windows)]
use std::thread;

use serde_json::{json, Map, Value};

/// 攒满这么多条就落盘（Python 版 BUFFER_RECORDS）。
pub const BUFFER_RECORDS: usize = 20;
/// 刷盘线程间隔秒数（Python 版 BUFFER_SECONDS）。
pub const BUFFER_SECONDS: u64 = 5;
/// 默认保留天数（Python 版 KEEP_DAYS；0 表示不清理）。
pub const KEEP_DAYS: i64 = 7;
/// 心跳文件写入间隔秒数（Python 版 HEARTBEAT_SECONDS）。
pub const HEARTBEAT_SECONDS: u64 = 10;
/// 单实例命名互斥量，与 Python 版同名（同一登录会话内只允许一个钩子）。
pub const MUTEX_NAME: &str = r"Local\WBAgentFocusHook";
/// 心跳文件名（内容为 epoch 秒整数文本，与 Python 版一致）。
pub const HEARTBEAT_FILE: &str = "hook.heartbeat";
/// pid 文件名（内容为钩子所在进程 pid 文本）。
pub const PID_FILE: &str = "hook.pid";
/// 采集暂停开关文件名：存在即暂停（privacy.py / store.rs 同一开关）。
pub const PAUSE_FILE: &str = "collection_paused";
/// 暂停开关的检查缓存秒数（Python 版 _collection_paused 的 2 秒）。
const PAUSE_CHECK_SECONDS: u64 = 2;
/// 互斥量被占时的重试间隔（原 service.py 监督线程 interval=15 秒）。
#[cfg(windows)]
const MUTEX_RETRY_SECONDS: u64 = 15;

fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn now_iso() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

fn today() -> chrono::NaiveDate {
    chrono::Local::now().date_naive()
}

fn lock_recover<'a, T>(m: &'a Mutex<T>) -> StdMutexGuard<'a, T> {
    // 钩子回调里 panic 过也不让锁毒化级联：恢复内层继续用。
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 一个窗口的快照信息（Python 版 describe() 的返回值）。
#[derive(Clone, Debug, PartialEq)]
pub struct WindowInfo {
    pub hwnd: i64,
    pub pid: u32,
    pub proc: String,
    pub exe: String,
    pub title: String,
    pub class: String,
    pub visible: bool,
}

impl WindowInfo {
    fn fields(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("hwnd".into(), json!(self.hwnd));
        m.insert("pid".into(), json!(self.pid));
        m.insert("proc".into(), json!(self.proc));
        m.insert("exe".into(), json!(self.exe));
        m.insert("title".into(), json!(self.title));
        m.insert("class".into(), json!(self.class));
        m.insert("visible".into(), json!(self.visible));
        m
    }
}

/// 组装一条 JSONL 记录（Python 版 Recorder.write 的 rec 构造）。
/// `t` 为 epoch 秒、保留毫秒（Python 版 round(time.time(), 3)）；
/// `iso` 为本地时间 `%Y-%m-%d %H:%M:%S`。
fn build_record(
    kind: &str,
    fields: Map<String, Value>,
    t: f64,
    iso: &str,
    extra: Option<&Map<String, Value>>,
) -> Value {
    let mut rec = Map::new();
    rec.insert("t".into(), json!((t * 1000.0).round() / 1000.0));
    rec.insert("iso".into(), json!(iso));
    rec.insert("ev".into(), json!(kind));
    rec.extend(fields);
    if let Some(extra) = extra {
        rec.extend(extra.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    Value::Object(rec)
}

/// 按天日志文件路径：`<data_dir>/<prefix>-YYYY-MM-DD.jsonl`。
fn log_path(data_dir: &Path, prefix: &str, day: &str) -> PathBuf {
    data_dir.join(format!("{prefix}-{day}.jsonl"))
}

/// 从日志文件名解析日期；格式不严格匹配 `<prefix>-YYYY-MM-DD.jsonl`
/// （含无效日期如 2026-02-30）返回 None，与 Python 版正则+fromisoformat
/// 的双重校验对应。
fn parse_log_day(prefix: &str, name: &str) -> Option<chrono::NaiveDate> {
    let rest = name
        .strip_prefix(prefix)?
        .strip_prefix('-')?
        .strip_suffix(".jsonl")?;
    if rest.len() != 10 {
        return None;
    }
    let day = chrono::NaiveDate::parse_from_str(rest, "%Y-%m-%d").ok()?;
    if day.format("%Y-%m-%d").to_string() != rest {
        return None;
    }
    Some(day)
}

/// 是否过期：`day < today - keep_days` 才删（keep_days<=0 不清理）。
/// 与 Python 版 purge_old 的 cutoff 判定逐字一致。
fn is_expired(day: chrono::NaiveDate, today: chrono::NaiveDate, keep_days: i64) -> bool {
    if keep_days <= 0 {
        return false;
    }
    match today.checked_sub_signed(chrono::Duration::days(keep_days)) {
        Some(cutoff) => day < cutoff,
        None => false,
    }
}

/// 删除过期日志，返回删除个数（Python 版 Recorder.purge_old）。
fn purge_old(data_dir: &Path, prefix: &str, keep_days: i64, today: chrono::NaiveDate) -> u64 {
    if keep_days <= 0 {
        return 0;
    }
    let Ok(rd) = fs::read_dir(data_dir) else {
        return 0;
    };
    let mut removed = 0u64;
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(day) = parse_log_day(prefix, &name) {
            if is_expired(day, today, keep_days) && fs::remove_file(entry.path()).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// 写心跳时间戳（Python 版 _write_heartbeat：epoch 秒整数文本）。
fn write_heartbeat(data_dir: &Path) {
    let _ = fs::write(
        data_dir.join(HEARTBEAT_FILE),
        format!("{:.0}", now_ts()),
    );
}

struct Inner {
    data_dir: PathBuf,
    prefix: String,
    keep_days: i64,
    fh: Option<File>,
    day: Option<String>,
    path: Option<PathBuf>,
    buf: Vec<String>,
    last_flush: f64,
    last: Option<(i64, String)>,
    count: u64,
    dropped: u64,
    purged: u64,
    pause_checked_at: Option<Instant>,
    paused: bool,
}

impl Inner {
    /// 采集是否暂停：`collection_paused` 文件存在即暂停，2 秒缓存
    /// （Python 版 _collection_paused）。
    fn collection_paused(&mut self) -> bool {
        let stale = self
            .pause_checked_at
            .map(|t| t.elapsed() >= Duration::from_secs(PAUSE_CHECK_SECONDS))
            .unwrap_or(true);
        if stale {
            self.pause_checked_at = Some(Instant::now());
            self.paused = self.data_dir.join(PAUSE_FILE).exists();
        }
        self.paused
    }

    fn flush_to_file(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        if self.fh.is_none() {
            if let Some(path) = &self.path {
                self.fh = OpenOptions::new().create(true).append(true).open(path).ok();
            }
        }
        if let Some(fh) = &mut self.fh {
            let text = self.buf.join("\n") + "\n";
            let _ = fh.write_all(text.as_bytes());
            let _ = fh.flush();
        }
        // 与 Python 版 _flush_to 一致：写失败也清缓冲，不无限积压。
        self.buf.clear();
    }

    /// 跨零点轮转：先把缓冲刷进旧文件，再切到今天的文件；
    /// 非首次打开时顺手清理过期日志（Python 版 _rotate_if_needed）。
    fn rotate_if_needed(&mut self) {
        let day = today().format("%Y-%m-%d").to_string();
        if self.fh.is_some() && self.day.as_deref() == Some(day.as_str()) {
            return;
        }
        if self.fh.is_some() {
            self.flush_to_file();
            self.fh = None;
        }
        self.path = Some(log_path(&self.data_dir, &self.prefix, &day));
        self.day = Some(day);
        if let Some(path) = &self.path {
            self.fh = OpenOptions::new().create(true).append(true).open(path).ok();
        }
        if self.last_flush != 0.0 {
            let purged = purge_old(&self.data_dir, &self.prefix, self.keep_days, today());
            self.purged += purged;
        }
    }

    fn flush(&mut self) {
        self.rotate_if_needed();
        self.flush_to_file();
        self.last_flush = now_ts();
    }
}

/// 按天分文件 + 缓冲写入 + 过期清理（Python 版 Recorder）。
///
/// 写入发生在钩子回调线程、刷盘发生在刷盘线程，内部一把锁串行化；
/// 所有方法取 `&self`，可放进 `Arc` 跨线程共享。
pub struct Recorder {
    inner: Mutex<Inner>,
    self_pid: u32,
}

impl Recorder {
    /// 默认配置：prefix=`focus`、保留 [`KEEP_DAYS`] 天。
    pub fn new(data_dir: PathBuf) -> std::io::Result<Self> {
        Self::with_options(data_dir, "focus", KEEP_DAYS)
    }

    /// 指定文件名前缀与保留天数（keep_days<=0 不清理）。
    /// 创建数据目录、打开今天的日志文件并清理过期日志，
    /// 与 Python 版 Recorder.__init__ 对应。
    pub fn with_options(
        data_dir: PathBuf,
        prefix: &str,
        keep_days: i64,
    ) -> std::io::Result<Self> {
        fs::create_dir_all(&data_dir)?;
        let rec = Recorder {
            inner: Mutex::new(Inner {
                data_dir,
                prefix: prefix.to_string(),
                keep_days,
                fh: None,
                day: None,
                path: None,
                buf: Vec::new(),
                last_flush: 0.0,
                last: None,
                count: 0,
                dropped: 0,
                purged: 0,
                pause_checked_at: None,
                paused: false,
            }),
            self_pid: std::process::id(),
        };
        {
            let mut inner = lock_recover(&rec.inner);
            inner.rotate_if_needed();
            let purged = purge_old(&inner.data_dir, &inner.prefix, inner.keep_days, today());
            inner.purged += purged;
        }
        Ok(rec)
    }

    /// 当前日志文件路径（跨零点后随之变化）。
    pub fn path(&self) -> Option<PathBuf> {
        lock_recover(&self.inner).path.clone()
    }

    /// 已记录条数。
    pub fn count(&self) -> u64 {
        lock_recover(&self.inner).count
    }

    /// 已丢弃条数（暂停期间、不可见且无标题的前台窗口）。
    pub fn dropped(&self) -> u64 {
        lock_recover(&self.inner).dropped
    }

    /// 已清理的过期日志文件数。
    pub fn purged(&self) -> u64 {
        lock_recover(&self.inner).purged
    }

    /// 刷盘：轮转检查 + 缓冲落盘（Python 版 flush）。
    pub fn flush(&self) {
        lock_recover(&self.inner).flush();
    }

    /// 由刷盘线程定期调用，保证低频事件也能及时落盘（Python 版 tick）。
    pub fn tick(&self) {
        self.flush();
    }

    /// 关闭：刷盘并关文件（Python 版 close）。
    pub fn close(&self) {
        let mut inner = lock_recover(&self.inner);
        inner.flush();
        inner.fh = None;
    }

    fn write_fields(
        &self,
        kind: &str,
        fields: Map<String, Value>,
        extra: Option<Map<String, Value>>,
    ) {
        let mut inner = lock_recover(&self.inner);
        if inner.collection_paused() {
            inner.dropped += 1;
            return;
        }
        // 写入前先轮转：新一天的第一条进新文件（见模块头差异说明）。
        inner.rotate_if_needed();
        let rec = build_record(kind, fields, now_ts(), &now_iso(), extra.as_ref());
        // serde_json 默认不转义非 ASCII，中文标题原样 UTF-8 落盘，
        // 与 Python 版 json.dumps(ensure_ascii=False) 一致。
        inner.buf.push(rec.to_string());
        inner.count += 1;
        if inner.buf.len() >= BUFFER_RECORDS {
            inner.flush();
        }
    }

    /// 记录一条窗口事件（Python 版 Recorder.write）。
    pub fn write(&self, kind: &str, info: &WindowInfo, extra: Option<Map<String, Value>>) {
        self.write_fields(kind, info.fields(), extra);
    }

    /// 是否 Core 自身窗口（按 pid 判定，见模块头差异说明）。
    fn is_self(&self, info: &WindowInfo) -> bool {
        info.pid != 0 && info.pid == self.self_pid
    }

    /// 前台切换事件（Python 版 on_foreground）：
    /// 不可见且无标题的窗口丢弃；与上一条 (hwnd, title) 相同则去重。
    pub fn on_foreground(&self, info: &WindowInfo) {
        if self.is_self(info) {
            return;
        }
        if !info.visible && info.title.is_empty() {
            lock_recover(&self.inner).dropped += 1;
            return;
        }
        let key = (info.hwnd, info.title.clone());
        {
            let mut inner = lock_recover(&self.inner);
            if inner.last.as_ref() == Some(&key) {
                return;
            }
            inner.last = Some(key);
        }
        self.write("focus", info, None);
    }

    /// 标题变更事件（Python 版 on_namechange）：只记当前前台窗口的
    /// 标题变化，无标题不记，与上一条相同则去重。
    /// `foreground_hwnd` 为调用方查到的当前前台窗口句柄。
    pub fn on_namechange(&self, info: &WindowInfo, foreground_hwnd: i64) {
        if self.is_self(info) || info.title.is_empty() || info.hwnd != foreground_hwnd {
            return;
        }
        let key = (info.hwnd, info.title.clone());
        {
            let mut inner = lock_recover(&self.inner);
            if inner.last.as_ref() == Some(&key) {
                return;
            }
            inner.last = Some(key);
        }
        self.write("title", info, None);
    }

    /// 窗口创建事件（Python 版 on_create；本实现常驻订阅，见模块头）。
    pub fn on_create(&self, info: &WindowInfo) {
        if self.is_self(info) {
            return;
        }
        self.write("create", info, None);
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // 进程正常退出路径上尽量把缓冲刷掉；被强杀时与 Python 版一样
        // 最多丢一个缓冲周期（5 秒 / 20 条）。
        if let Ok(mut inner) = self.inner.lock() {
            inner.flush();
        }
    }
}

/// 启动活动钩子线程（默认保留 [`KEEP_DAYS`] 天）。
///
/// `data_dir` 为感知目录 `~/.wbagent/perception`
/// （即 `Paths::perception_dir`）。非 Windows 平台为空实现，
/// 可安全无条件调用。线程常驻：抢单实例互斥量、订阅 WinEvent、
/// 跑消息循环；已有钩子（旧 Python 版或另一 Core 实例）在跑时
/// 每 15 秒重试抢锁，抢到前不写心跳。
pub fn spawn_activity_hook(data_dir: PathBuf) {
    spawn_activity_hook_with_keep_days(data_dir, KEEP_DAYS);
}

/// 同 [`spawn_activity_hook`]，可指定保留天数
/// （对应配置 `activity_retention_days`，Python 版经 `--keep-days` 传入；
/// keep_days<=0 不清理）。
pub fn spawn_activity_hook_with_keep_days(data_dir: PathBuf, keep_days: i64) {
    #[cfg(not(windows))]
    {
        let _ = (data_dir, keep_days);
    }
    #[cfg(windows)]
    {
        let _ = thread::Builder::new()
            .name("activity-hook".to_string())
            .spawn(move || run_hook(data_dir, keep_days));
    }
}

// ------------------------------------------------------------------ Windows

#[cfg(windows)]
const EVENT_SYSTEM_FOREGROUND: u32 = 0x0003;
#[cfg(windows)]
const EVENT_OBJECT_CREATE: u32 = 0x8000;
#[cfg(windows)]
const EVENT_OBJECT_NAMECHANGE: u32 = 0x800C;
#[cfg(windows)]
const OBJID_WINDOW: i32 = 0;
#[cfg(windows)]
const WINEVENT_OUTOFCONTEXT: u32 = 0x0000;
#[cfg(windows)]
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
#[cfg(windows)]
const ERROR_ALREADY_EXISTS: u32 = 183;

/// 手写 Win32 FFI，风格与 exec.rs 的 `mod win` 一致（不引入新依赖）。
#[cfg(windows)]
#[allow(clippy::upper_case_acronyms)]
pub(crate) mod win {
    use std::ffi::c_void;

    pub type Handle = *mut c_void;
    pub type Hwnd = *mut c_void;
    pub type WinEventProc =
        unsafe extern "system" fn(Handle, u32, Hwnd, i32, i32, u32, u32);

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Point {
        pub x: i32,
        pub y: i32,
    }

    #[repr(C)]
    pub struct Msg {
        pub hwnd: Hwnd,
        pub message: u32,
        pub w_param: usize,
        pub l_param: isize,
        pub time: u32,
        pub pt: Point,
        pub l_private: u32,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        pub fn SetWinEventHook(
            event_min: u32,
            event_max: u32,
            hmod_win_event_proc: *mut c_void,
            pfn_win_event_proc: WinEventProc,
            id_process: u32,
            id_thread: u32,
            dw_flags: u32,
        ) -> Handle;
        pub fn UnhookWinEvent(h_win_event_hook: Handle) -> i32;
        pub fn GetWindowThreadProcessId(hwnd: Hwnd, lpdw_process_id: *mut u32) -> u32;
        pub fn GetWindowTextW(hwnd: Hwnd, lp_string: *mut u16, n_max_count: i32) -> i32;
        pub fn GetClassNameW(hwnd: Hwnd, lp_class_name: *mut u16, n_max_count: i32) -> i32;
        pub fn GetForegroundWindow() -> Hwnd;
        pub fn IsWindowVisible(hwnd: Hwnd) -> i32;
        pub fn GetMessageW(
            lp_msg: *mut Msg,
            hwnd: Hwnd,
            w_msg_filter_min: u32,
            w_msg_filter_max: u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn OpenProcess(
            dw_desired_access: u32,
            b_inherit_handle: i32,
            dw_process_id: u32,
        ) -> Handle;
        pub fn QueryFullProcessImageNameW(
            h_process: Handle,
            dw_flags: u32,
            lp_exe_name: *mut u16,
            lpdw_size: *mut u32,
        ) -> i32;
        pub fn CloseHandle(h_object: Handle) -> i32;
        pub fn CreateMutexW(
            lp_mutex_attributes: *mut c_void,
            b_initial_owner: i32,
            lp_name: *const u16,
        ) -> Handle;
        pub fn ReleaseMutex(h_mutex: Handle) -> i32;
        pub fn GetLastError() -> u32;
    }
}

/// 回调要用的记录器（WinEventProc 拿不到闭包上下文，只能走静态槽）。
#[cfg(windows)]
static RECORDER: Mutex<Option<Arc<Recorder>>> = Mutex::new(None);

/// pid -> (exe 全路径, 进程名) 缓存（Python 版 _pid_cache；
/// 额外加了容量上限防长驻进程无限增长，超限整表清空）。
#[cfg(windows)]
static PID_CACHE: Mutex<Option<HashMap<u32, (String, String)>>> = Mutex::new(None);

#[cfg(windows)]
fn proc_info(pid: u32) -> (String, String) {
    if let Some(hit) = lock_recover(&PID_CACHE)
        .as_ref()
        .and_then(|cache| cache.get(&pid).cloned())
    {
        return hit;
    }
    let res = query_process(pid);
    let mut cache = lock_recover(&PID_CACHE);
    let map = cache.get_or_insert_with(HashMap::new);
    if map.len() > 4096 {
        map.clear();
    }
    map.insert(pid, res.clone());
    res
}

#[cfg(windows)]
pub(crate) fn query_process(pid: u32) -> (String, String) {
    let mut exe = String::new();
    if pid != 0 {
        unsafe {
            let h = win::OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if !h.is_null() {
                let mut buf = [0u16; 1024];
                let mut size: u32 = 1024;
                if win::QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut size) != 0 {
                    exe = String::from_utf16_lossy(&buf[..(size as usize).min(1024)]);
                }
                win::CloseHandle(h);
            }
        }
    }
    let proc = exe
        .rsplit(|c| c == '\\' || c == '/')
        .next()
        .unwrap_or("")
        .to_string();
    (exe, proc)
}

#[cfg(windows)]
fn window_text(hwnd: win::Hwnd, title: bool) -> String {
    // 与 Python 版一致：512 个 UTF-16 单元缓冲，超长标题截断。
    let mut buf = [0u16; 512];
    let len = unsafe {
        if title {
            win::GetWindowTextW(hwnd, buf.as_mut_ptr(), 512)
        } else {
            win::GetClassNameW(hwnd, buf.as_mut_ptr(), 512)
        }
    };
    if len <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..(len as usize).min(511)])
    }
}

/// 采集一个窗口的快照信息（Python 版 describe）。
#[cfg(windows)]
fn describe(hwnd: win::Hwnd) -> Option<WindowInfo> {
    if hwnd.is_null() {
        return None;
    }
    let mut pid: u32 = 0;
    unsafe {
        win::GetWindowThreadProcessId(hwnd, &mut pid);
    }
    let (exe, proc) = proc_info(pid);
    Some(WindowInfo {
        hwnd: hwnd as isize as i64,
        pid,
        proc,
        exe,
        title: window_text(hwnd, true),
        class: window_text(hwnd, false),
        visible: unsafe { win::IsWindowVisible(hwnd) } != 0,
    })
}

/// WinEvent 回调：按事件码分发（Python 版 make_cb 的三路回调合并为一）。
/// panic 不能穿过 FFI 边界：catch 后按 Python 版写一条 ev:"error" 记录。
#[cfg(windows)]
unsafe extern "system" fn win_event_proc(
    _hook: win::Handle,
    event: u32,
    hwnd: win::Hwnd,
    id_object: i32,
    id_child: i32,
    _id_thread: u32,
    _time: u32,
) {
    let Some(rec) = lock_recover(&RECORDER).clone() else {
        return;
    };
    let hwnd_val = hwnd as isize;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let hwnd = hwnd_val as win::Hwnd;
        match event {
            EVENT_SYSTEM_FOREGROUND => {
                if let Some(info) = describe(hwnd) {
                    rec.on_foreground(&info);
                }
            }
            EVENT_OBJECT_NAMECHANGE if id_object == OBJID_WINDOW && id_child == 0 => {
                if let Some(info) = describe(hwnd) {
                    let fg = unsafe { win::GetForegroundWindow() } as isize as i64;
                    rec.on_namechange(&info, fg);
                }
            }
            EVENT_OBJECT_CREATE if id_object == OBJID_WINDOW && id_child == 0 => {
                if let Some(info) = describe(hwnd) {
                    rec.on_create(&info);
                }
            }
            _ => {}
        }
    }));
    if let Err(payload) = result {
        let msg = if let Some(s) = payload.downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = payload.downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown".to_string()
        };
        let mut fields = Map::new();
        fields.insert("hwnd".into(), json!(hwnd_val as i64));
        let mut extra = Map::new();
        extra.insert("err".into(), json!(format!("panic: {msg}")));
        rec.write_fields("error", fields, Some(extra));
    }
}

/// 抢命名互斥量；已被占用（旧 Python 钩子或另一 Core 实例在跑）时
/// 每 [`MUTEX_RETRY_SECONDS`] 秒重试，直到抢到为止。
#[cfg(windows)]
fn acquire_single_instance() -> win::Handle {
    let name: Vec<u16> = MUTEX_NAME.encode_utf16().chain(std::iter::once(0)).collect();
    loop {
        let h = unsafe { win::CreateMutexW(std::ptr::null_mut(), 1, name.as_ptr()) };
        if !h.is_null() {
            // 必须紧跟 CreateMutexW 读 GetLastError，中间不能有别的 Win32 调用。
            let err = unsafe { win::GetLastError() };
            if err != ERROR_ALREADY_EXISTS {
                return h;
            }
            unsafe {
                win::CloseHandle(h);
            }
        }
        thread::sleep(Duration::from_secs(MUTEX_RETRY_SECONDS));
    }
}

#[cfg(windows)]
struct MutexGuard(win::Handle);

#[cfg(windows)]
impl Drop for MutexGuard {
    fn drop(&mut self) {
        unsafe {
            win::ReleaseMutex(self.0);
            win::CloseHandle(self.0);
        }
    }
}

#[cfg(windows)]
struct HooksGuard(Vec<win::Handle>);

#[cfg(windows)]
impl Drop for HooksGuard {
    fn drop(&mut self) {
        for h in &self.0 {
            unsafe {
                win::UnhookWinEvent(*h);
            }
        }
    }
}

#[cfg(windows)]
struct RecorderSlotGuard;

#[cfg(windows)]
impl Drop for RecorderSlotGuard {
    fn drop(&mut self) {
        *lock_recover(&RECORDER) = None;
    }
}

/// 钩子线程主体（Python 版 run() 的非 selftest 路径）。
#[cfg(windows)]
fn run_hook(data_dir: PathBuf, keep_days: i64) {
    if fs::create_dir_all(&data_dir).is_err() {
        return;
    }
    let _mutex = MutexGuard(acquire_single_instance());
    let pid_path = data_dir.join(PID_FILE);
    let _ = fs::write(&pid_path, std::process::id().to_string());
    write_heartbeat(&data_dir);

    let rec = match Recorder::with_options(data_dir.clone(), "focus", keep_days) {
        Ok(rec) => Arc::new(rec),
        Err(_) => {
            let _ = fs::remove_file(&pid_path);
            return;
        }
    };
    *lock_recover(&RECORDER) = Some(Arc::clone(&rec));
    let _slot = RecorderSlotGuard;

    let mut hooks = HooksGuard(Vec::new());
    for event in [
        EVENT_SYSTEM_FOREGROUND,
        EVENT_OBJECT_NAMECHANGE,
        EVENT_OBJECT_CREATE,
    ] {
        let h = unsafe {
            win::SetWinEventHook(
                event,
                event,
                std::ptr::null_mut(),
                win_event_proc,
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        };
        if h.is_null() {
            let _ = fs::remove_file(&pid_path);
            return;
        }
        hooks.0.push(h);
    }

    // 启动记录立即落盘，方便外部确认钩子活着（Python 版同）。
    // 前台若是 Core 自身窗口，按无前台处理（hwnd:0）。
    let start = describe(unsafe { win::GetForegroundWindow() })
        .filter(|info| info.pid != std::process::id());
    let mut extra = Map::new();
    extra.insert("pid_self".into(), json!(std::process::id()));
    match &start {
        Some(info) => rec.write("start", info, Some(extra)),
        None => {
            let mut fields = Map::new();
            fields.insert("hwnd".into(), json!(0));
            rec.write_fields("start", fields, Some(extra));
        }
    }
    rec.flush();

    // 刷盘 + 心跳线程：每 BUFFER_SECONDS 秒刷盘，心跳每
    // HEARTBEAT_SECONDS 秒写一次（首次刷盘时即写，与 Python 版同）。
    // 注意消息循环不能改用 PeekMessage 轮询：OUTOFCONTEXT 回调
    // 依赖 GetMessage 泵送（Python 版 flusher 注释的实测结论）。
    let stop = Arc::new(AtomicBool::new(false));
    let flusher = {
        let rec = Arc::clone(&rec);
        let stop = Arc::clone(&stop);
        let dir = data_dir.clone();
        thread::spawn(move || {
            let mut last_hb: Option<Instant> = None;
            while !stop.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_secs(BUFFER_SECONDS));
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                rec.tick();
                let due = last_hb
                    .map(|t| t.elapsed() >= Duration::from_secs(HEARTBEAT_SECONDS))
                    .unwrap_or(true);
                if due {
                    write_heartbeat(&dir);
                    last_hb = Some(Instant::now());
                }
            }
        })
    };

    let mut msg = win::Msg {
        hwnd: std::ptr::null_mut(),
        message: 0,
        w_param: 0,
        l_param: 0,
        time: 0,
        pt: win::Point { x: 0, y: 0 },
        l_private: 0,
    };
    // 与 Python 版一致：只泵 GetMessage，不 Translate/Dispatch。
    while unsafe { win::GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {}

    stop.store(true, Ordering::SeqCst);
    let _ = flusher.join();
    drop(hooks);
    rec.close();
    let _ = fs::remove_file(&pid_path);
    // _slot / _mutex 在此按声明逆序 drop：清回调槽、释放互斥量。
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let seq = TEMP_SEQ.fetch_add(1, AtomicOrdering::SeqCst);
            let dir = std::env::temp_dir().join(format!(
                "core-activity-test-{}-{}-{}",
                std::process::id(),
                tag,
                seq
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn info(pid: u32, hwnd: i64, title: &str) -> WindowInfo {
        WindowInfo {
            hwnd,
            pid,
            proc: "chrome.exe".into(),
            exe: r"C:\Program Files\Chrome\chrome.exe".into(),
            title: title.into(),
            class: "Chrome_WidgetWin_1".into(),
            visible: true,
        }
    }

    fn other_pid() -> u32 {
        std::process::id().wrapping_add(1000)
    }

    fn read_lines(path: &Path) -> Vec<Value> {
        fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn log_path_naming() {
        let p = log_path(Path::new("/data/perception"), "focus", "2026-12-16");
        assert_eq!(p, Path::new("/data/perception/focus-2026-12-16.jsonl"));
        // 读取层 store.rs 按文件名长 22 校验 focus-YYYY-MM-DD.jsonl。
        assert_eq!(p.file_name().unwrap().to_string_lossy().len(), 22);
    }

    #[test]
    fn parse_log_day_strict() {
        assert_eq!(
            parse_log_day("focus", "focus-2026-12-16.jsonl"),
            chrono::NaiveDate::from_ymd_opt(2026, 12, 16)
        );
        assert_eq!(parse_log_day("focus", "focus-2026-02-30.jsonl"), None);
        assert_eq!(parse_log_day("focus", "focus-2026-2-16.jsonl"), None);
        assert_eq!(parse_log_day("focus", "focus-2026-12-16.jsonl.bak"), None);
        assert_eq!(parse_log_day("focus", "selftest-2026-12-16.jsonl"), None);
        assert_eq!(parse_log_day("focus", "focus.jsonl"), None);
        assert_eq!(parse_log_day("focus", "hook.heartbeat"), None);
    }

    #[test]
    fn expiry_boundary_matches_python() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
        let cutoff = chrono::NaiveDate::from_ymd_opt(2026, 12, 9).unwrap();
        let before = chrono::NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        // Python 版：cutoff = today - 7 天，d < cutoff 才删。
        assert!(!is_expired(today, today, 7));
        assert!(!is_expired(cutoff, today, 7));
        assert!(is_expired(before, today, 7));
        // keep_days<=0 不清理。
        assert!(!is_expired(before, today, 0));
        assert!(!is_expired(before, today, -1));
    }

    #[test]
    fn purge_old_removes_only_expired_focus_logs() {
        let tmp = TempDir::new("purge");
        let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
        for name in [
            "focus-2026-12-08.jsonl",    // 过期，删
            "focus-2026-12-09.jsonl",    // 边界，留
            "focus-2026-12-16.jsonl",    // 今天，留
            "selftest-2020-01-01.jsonl", // 前缀不同，留
            "collection_paused",         // 非日志，留
            "hook.heartbeat",            // 非日志，留
        ] {
            fs::write(tmp.0.join(name), "x\n").unwrap();
        }
        assert_eq!(purge_old(&tmp.0, "focus", 7, today), 1);
        assert!(!tmp.0.join("focus-2026-12-08.jsonl").exists());
        assert!(tmp.0.join("focus-2026-12-09.jsonl").exists());
        assert!(tmp.0.join("focus-2026-12-16.jsonl").exists());
        assert!(tmp.0.join("selftest-2020-01-01.jsonl").exists());
        assert!(tmp.0.join("collection_paused").exists());
        // keep_days=0 不清理。
        assert_eq!(purge_old(&tmp.0, "focus", 0, today), 0);
    }

    #[test]
    fn record_format_matches_python_fields() {
        let rec = build_record(
            "focus",
            info(4242, 123456, "新标签页 - Google Chrome").fields(),
            1_765_000_000.1234,
            "2026-12-16 08:20:00",
            None,
        );
        assert_eq!(rec["t"], json!(1_765_000_000.123));
        assert_eq!(rec["iso"], json!("2026-12-16 08:20:00"));
        assert_eq!(rec["ev"], json!("focus"));
        assert_eq!(rec["hwnd"], json!(123456));
        assert_eq!(rec["pid"], json!(4242));
        assert_eq!(rec["proc"], json!("chrome.exe"));
        assert_eq!(rec["title"], json!("新标签页 - Google Chrome"));
        assert_eq!(rec["class"], json!("Chrome_WidgetWin_1"));
        assert_eq!(rec["visible"], json!(true));
        // 中文不转义（ensure_ascii=False 等价）。
        assert!(rec.to_string().contains("新标签页"));

        // start 记录的 extra（pid_self）与无前台时的 hwnd:0 形态。
        let mut fields = Map::new();
        fields.insert("hwnd".into(), json!(0));
        let mut extra = Map::new();
        extra.insert("pid_self".into(), json!(999));
        let start = build_record("start", fields, 1.0, "2026-12-16 08:20:00", Some(&extra));
        assert_eq!(start["ev"], json!("start"));
        assert_eq!(start["hwnd"], json!(0));
        assert_eq!(start["pid_self"], json!(999));
    }

    #[test]
    fn recorder_buffers_until_full_then_flushes() {
        let tmp = TempDir::new("buffer");
        let rec = Recorder::new(tmp.0.clone()).unwrap();
        let path = rec.path().unwrap();
        assert_eq!(
            path.file_name().unwrap().to_string_lossy(),
            format!("focus-{}.jsonl", today().format("%Y-%m-%d"))
        );
        for i in 0..BUFFER_RECORDS - 1 {
            rec.write("focus", &info(other_pid(), 100 + i as i64, "标题"), None);
        }
        assert_eq!(read_lines(&path).len(), 0, "未攒满不应落盘");
        rec.write("focus", &info(other_pid(), 999, "标题"), None);
        assert_eq!(read_lines(&path).len(), BUFFER_RECORDS, "攒满应自动落盘");
        assert_eq!(rec.count(), BUFFER_RECORDS as u64);
    }

    #[test]
    fn recorder_pause_file_drops_records() {
        let tmp = TempDir::new("paused");
        fs::write(tmp.0.join(PAUSE_FILE), "paused\n").unwrap();
        let rec = Recorder::new(tmp.0.clone()).unwrap();
        rec.on_foreground(&info(other_pid(), 1, "标题"));
        rec.flush();
        assert_eq!(read_lines(&rec.path().unwrap()).len(), 0);
        assert_eq!(rec.dropped(), 1);
        assert_eq!(rec.count(), 0);
    }

    #[test]
    fn foreground_dedup_invisible_and_self_filter() {
        let tmp = TempDir::new("fg");
        let rec = Recorder::new(tmp.0.clone()).unwrap();
        let a = info(other_pid(), 10, "窗口 A");
        rec.on_foreground(&a);
        rec.on_foreground(&a); // 同 (hwnd,title) 去重
        rec.on_foreground(&info(other_pid(), 10, "窗口 A 改名"));
        // 不可见且无标题：丢弃。
        let mut ghost = info(other_pid(), 11, "");
        ghost.visible = false;
        rec.on_foreground(&ghost);
        // Core 自身窗口（pid == 本进程）：过滤。
        rec.on_foreground(&info(std::process::id(), 12, "主机智能体"));
        rec.flush();
        let lines = read_lines(&rec.path().unwrap());
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["title"], json!("窗口 A"));
        assert_eq!(lines[1]["title"], json!("窗口 A 改名"));
        assert!(lines.iter().all(|l| l["ev"] == json!("focus")));
    }

    #[test]
    fn namechange_only_for_foreground_with_title() {
        let tmp = TempDir::new("title");
        let rec = Recorder::new(tmp.0.clone()).unwrap();
        rec.on_namechange(&info(other_pid(), 20, "后台标题"), 21); // 非前台
        rec.on_namechange(&info(other_pid(), 20, ""), 20); // 无标题
        rec.on_namechange(&info(other_pid(), 20, "前台标题"), 20);
        rec.on_namechange(&info(other_pid(), 20, "前台标题"), 20); // 去重
        rec.on_create(&info(other_pid(), 30, "新窗口"));
        rec.on_create(&info(std::process::id(), 31, "Core 自己的窗")); // 自身过滤
        rec.flush();
        let lines = read_lines(&rec.path().unwrap());
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["ev"], json!("title"));
        assert_eq!(lines[1]["ev"], json!("create"));
    }

    #[test]
    fn recorder_purges_expired_on_startup() {
        let tmp = TempDir::new("startup-purge");
        fs::write(tmp.0.join("focus-2020-01-01.jsonl"), "old\n").unwrap();
        fs::write(tmp.0.join("selftest-2020-01-01.jsonl"), "old\n").unwrap();
        let rec = Recorder::new(tmp.0.clone()).unwrap();
        assert!(!tmp.0.join("focus-2020-01-01.jsonl").exists());
        assert!(tmp.0.join("selftest-2020-01-01.jsonl").exists());
        assert_eq!(rec.purged(), 1);
    }

    #[test]
    fn heartbeat_file_is_epoch_seconds() {
        let tmp = TempDir::new("heartbeat");
        write_heartbeat(&tmp.0);
        let text = fs::read_to_string(tmp.0.join(HEARTBEAT_FILE)).unwrap();
        let ts: f64 = text.trim().parse().unwrap();
        assert!((now_ts() - ts).abs() < 5.0);
    }

    #[cfg(not(windows))]
    #[test]
    fn spawn_is_noop_off_windows() {
        let tmp = TempDir::new("spawn-noop");
        spawn_activity_hook(tmp.0.clone());
        spawn_activity_hook_with_keep_days(tmp.0.clone(), 0);
        assert!(!tmp.0.join(HEARTBEAT_FILE).exists());
    }
}
