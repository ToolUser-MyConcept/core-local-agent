use serde::Serialize;
use serde_json::{Map, Value};
use std::sync::Mutex;

pub const KEY: &str = "running_apps_enabled";
pub fn enabled(cfg: &Map<String, Value>) -> bool {
    cfg.get(KEY).map_or(true, |v| v.as_bool() == Some(true))
}

#[derive(Serialize, Debug)]
pub struct Window {
    pub pid: u32,
    pub title: String,
    pub foreground: bool,
}
#[derive(Serialize, Debug)]
pub struct App {
    pub name: String,
    pub process: String,
    pub foreground: bool,
    pub windows: Vec<Window>,
}
#[derive(Serialize, Debug)]
pub struct Snapshot {
    pub captured_at_ms: i64,
    pub apps: Vec<App>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<&'static str>,
}

impl Snapshot {
    fn empty(note: Option<&'static str>) -> Self {
        Self {
            captured_at_ms: chrono::Utc::now().timestamp_millis(),
            apps: vec![],
            note,
        }
    }
    fn add(&mut self, process: String, name: String, window: Window) {
        if let Some(app) = self.apps.iter_mut().find(|a| {
            a.process.eq_ignore_ascii_case(&process)
                && a.name.eq_ignore_ascii_case(&name)
                && (!process.is_empty() || a.windows[0].pid == window.pid)
        }) {
            app.foreground |= window.foreground;
            app.windows.push(window);
        } else {
            self.apps.push(App {
                name,
                process,
                foreground: window.foreground,
                windows: vec![window],
            });
        }
    }

    fn summary(&self) -> Option<String> {
        if self.note.is_some() || self.apps.is_empty() {
            return None;
        }
        let front = self
            .apps
            .iter()
            .find(|a| a.foreground)
            .and_then(|a| {
                let w = a.windows.iter().find(|w| w.foreground)?;
                Some(format!(
                    "{}（窗口 {}）",
                    quoted(&a.name, 40),
                    quoted(&w.title, 100)
                ))
            })
            .unwrap_or_else(|| "未识别".into());
        let mut names = String::new();
        for a in self.apps.iter().filter(|a| !a.foreground) {
            let name = quoted(&a.name, 40);
            if names.chars().count() + name.chars().count() > 180 {
                names.push_str("…");
                break;
            }
            if !names.is_empty() {
                names.push('、');
            }
            names.push_str(&name);
        }
        Some(format!(
            "当前前台：{front}；其他运行应用：{}",
            if names.is_empty() { "无" } else { &names }
        ))
    }
}

fn quoted(s: &str, limit: usize) -> String {
    let value: String = s
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '\u{2028}' | '\u{2029}'))
        .take(limit)
        .collect();
    Value::String(crate::core::policy::redact(&value)).to_string()
}

pub(super) fn display_name(process: &str, exe: &str) -> String {
    let stem = std::path::Path::new(process)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    match stem.to_ascii_lowercase().as_str() {
        "weixin" | "wechat" => "微信".into(),
        "notepad" => "记事本".into(),
        "chrome" => "Chrome".into(),
        "explorer" => "文件资源管理器".into(),
        "msedge" => "Edge".into(),
        "core" => "Core".into(),
        s if s.starts_with("core-agent-") => "Core".into(),
        "bun"
            if exe
                .to_ascii_lowercase()
                .ends_with(r"\toonflow\app\bin\bun.exe") =>
        {
            "Toonflow".into()
        }
        "" => "未知应用".into(),
        _ => stem.to_owned(),
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use crate::core::activity::{query_process, win::*};
    use std::ffi::c_void;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumWindows(cb: unsafe extern "system" fn(Hwnd, isize) -> i32, data: isize) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetLastError(code: u32);
    }
    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmGetWindowAttribute(hwnd: Hwnd, attr: u32, value: *mut c_void, size: u32) -> i32;
    }
    pub fn foreground() -> usize {
        unsafe { GetForegroundWindow() as usize }
    }

    // Only collect handles inside the callback. No Rust panic crosses the ABI.
    unsafe extern "system" fn collect(hwnd: Hwnd, data: isize) -> i32 {
        let handles = unsafe { &mut *(data as *mut Vec<Hwnd>) };
        if handles.try_reserve(1).is_err() {
            return 0;
        }
        handles.push(hwnd);
        1
    }
    pub fn read(front: usize) -> Option<Snapshot> {
        let mut handles: Vec<Hwnd> = vec![];
        let mut out = Snapshot::empty(None);
        let mut processes = std::collections::HashMap::new();
        // EnumWindows is synchronous. Each handle may disappear before inspection.
        unsafe {
            if EnumWindows(collect, (&mut handles as *mut Vec<Hwnd>) as isize) == 0 {
                return None;
            }
            for hwnd in handles {
                if IsWindowVisible(hwnd) == 0 {
                    continue;
                }
                let mut class = [0u16; 128];
                let n = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32);
                if n <= 0
                    || matches!(
                        String::from_utf16_lossy(&class[..n as usize]).as_str(),
                        "Progman"
                            | "WorkerW"
                            | "Shell_TrayWnd"
                            | "Shell_SecondaryTrayWnd"
                            | "NotifyIconOverflowWindow"
                            | "Shell_InputSwitchTopLevelWindow"
                            | "MultitaskingViewFrame"
                            | "tooltips_class32"
                    )
                {
                    continue;
                }
                let mut cloaked = 0u32;
                if DwmGetWindowAttribute(hwnd, 14, (&mut cloaked as *mut u32).cast(), 4) == 0
                    && cloaked != 0
                {
                    continue;
                }
                let mut pid = 0;
                if GetWindowThreadProcessId(hwnd, &mut pid) == 0 || pid == 0 {
                    continue;
                }
                let mut text = [0u16; 1024];
                SetLastError(0);
                let len = GetWindowTextW(hwnd, text.as_mut_ptr(), text.len() as i32);
                let title = if len > 0 {
                    crate::core::policy::redact(&String::from_utf16_lossy(&text[..len as usize]))
                } else if GetLastError() == 5 {
                    "（标题不可见）".into()
                } else {
                    continue;
                };
                if title.trim().is_empty() {
                    continue;
                }
                let (exe, process) = processes
                    .entry(pid)
                    .or_insert_with(|| query_process(pid))
                    .clone();
                let name = display_name(&process, &exe);
                out.add(
                    process,
                    name,
                    Window {
                        pid,
                        title,
                        foreground: hwnd as usize == front,
                    },
                );
            }
        }
        Some(out)
    }
}
#[cfg(not(windows))]
mod platform {
    pub fn foreground() -> usize {
        0
    }
    pub fn read(_: usize) -> Option<super::Snapshot> {
        None
    }
}

pub fn snapshot() -> Snapshot {
    let front = platform::foreground();
    platform::read(front).unwrap_or_else(|| Snapshot::empty(Some("暂时无法枚举应用窗口。")))
}

// Per service, memory only. An explicit tool request always bypasses the summary cache.
#[derive(Default)]
pub struct SummaryCache(Mutex<Option<(usize, String)>>);
impl SummaryCache {
    pub fn clear(&self) {
        if let Ok(mut c) = self.0.lock() {
            *c = None;
        }
    }
    fn resolve(&self, front: usize, read: impl FnOnce() -> Option<Snapshot>) -> Option<String> {
        let mut c = self.0.lock().ok()?;
        if let Some((last, text)) = c.as_ref() {
            if *last == front && front != 0 {
                return Some(text.clone());
            }
        }
        *c = None;
        let text = read()?.summary()?;
        *c = Some((front, text.clone()));
        Some(text)
    }
    pub fn summary(&self) -> Option<String> {
        let front = platform::foreground();
        self.resolve(front, || platform::read(front))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Snapshot {
        let mut s = Snapshot::empty(None);
        for (p, pid, t, f) in [
            ("chrome.exe", 1, "private", false),
            ("Chrome.exe", 2, "front\ntext", true),
            ("Weixin.exe", 3, "other", false),
            ("notepad.exe", 4, "（标题不可见）", false),
        ] {
            s.add(
                p.into(),
                display_name(p, ""),
                Window {
                    pid,
                    title: t.into(),
                    foreground: f,
                },
            );
        }
        s
    }
    #[test]
    fn grouping_focus_cache_privacy() {
        let mut s = sample();
        assert_eq!(s.apps.len(), 3);
        assert_eq!(s.apps[0].windows.len(), 2);
        assert_eq!(s.apps[0].windows[1].pid, 2);
        let cache = SummaryCache::default();
        let a = cache.resolve(1, || Some(sample())).unwrap();
        assert!(a.contains("fronttext") && a.contains("微信") && a.contains("记事本"));
        assert!(!a.contains("private") && !a.contains("other") && !a.contains("不可见"));
        for _ in 0..20 {
            assert_eq!(cache.resolve(1, || panic!()).unwrap(), a);
        }
        s.apps[0].foreground = false;
        s.apps[0].windows[1].foreground = false;
        s.apps[1].foreground = true;
        s.apps[1].windows[0].foreground = true;
        let b = cache.resolve(2, || Some(s)).unwrap();
        assert!(b.contains("other") && !b.contains("fronttext"));
        assert!(cache.resolve(3, || None).is_none());
        assert!(cache
            .resolve(3, || Some(Snapshot::empty(Some("不可用"))))
            .is_none());
    }
}

pub fn needs_target(text: &str) -> bool {
    ["关掉", "关闭", "关了", "退出", "关一下", "关上"]
        .iter()
        .any(|s| text.contains(s))
        && ["前台", "这个", "当前窗口", "刚才那个", "正在看", "当前应用"]
            .iter()
            .any(|s| text.contains(s))
        && !["开关", "感知", "设置"].iter().any(|s| text.contains(s))
}
pub fn asks_current(text: &str) -> bool {
    [
        "开着什么",
        "开着哪些",
        "正在用什么",
        "正在运行什么",
        "哪些应用在运行",
        "哪个在前台",
        "前台是",
        "前台窗口是什么",
    ]
    .iter()
    .any(|s| text.contains(s))
        || (["现在", "当前", "正在"].iter().any(|s| text.contains(s))
            && [
                "哪些程序",
                "哪些应用",
                "什么软件",
                "哪些软件",
                "哪个窗口",
                "哪些窗口",
                "什么应用",
            ]
            .iter()
            .any(|s| text.contains(s)))
}
pub fn has_target(text: &str) -> bool {
    serde_json::from_str::<Value>(text).ok().is_some_and(|v| {
        v["apps"].as_array().is_some_and(|apps| {
            apps.iter()
                .any(|a| a["foreground"] == true && a["name"] != "Core" && a["name"] != "未知应用")
        })
    })
}
