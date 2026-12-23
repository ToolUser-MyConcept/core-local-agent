//! UI Automation monitor with guarded local input. COM objects stay on the worker thread.
//! Only the latest snapshot survives, in memory. No clipboard, pixels or ValuePattern.
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub const KEY: &str = "desktop_awareness_enabled";
pub const TOOL: &str = "inspect_desktop";
pub fn configured(cfg: &Map<String, Value>) -> bool {
    cfg.get(KEY).is_none_or(|v| v.as_bool() == Some(true))
}
pub fn enabled(cfg: &Map<String, Value>) -> bool {
    configured(cfg) && super::running::enabled(cfg)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Target {
    hwnd: usize,
    pid: u32,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
struct Control {
    role: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    label: String,
    enabled: bool,
    focused: bool,
    rect: [i32; 4],
}
#[derive(Debug, PartialEq, Serialize)]
struct View {
    app: String,
    focus: Option<&'static str>,
    controls: Vec<Control>,
    truncated: bool,
}
struct Frame {
    target: Target,
    when: Instant,
    timestamp: i64,
    view: View,
}
#[derive(Default)]
struct State {
    active: bool,
    epoch: u64,
    revision: u64,
    request: u64,
    completed: u64,
    last: Option<Frame>,
}
#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}
#[derive(Default)]
pub struct Monitor(Arc<Shared>);

impl Monitor {
    pub fn set(&self, on: bool) {
        let mut s = self.0.state.lock().unwrap();
        if s.active == on {
            return;
        }
        s.epoch += 1;
        s.last = None;
        s.active = on;
        self.0.wake.notify_all();
        #[cfg(windows)]
        if on {
            let epoch = s.epoch;
            let shared = Arc::downgrade(&self.0);
            if std::thread::Builder::new()
                .name("desktop-uia".into())
                .spawn(move || platform::run(shared, epoch))
                .is_err()
            {
                s.active = false;
            }
        }
    }
    #[cfg(windows)]
    pub(super) fn highlight(
        &self,
        session: &Session,
        revision: u64,
        id: u64,
    ) -> Result<(), String> {
        let (t, epoch) = session.pinned.ok_or("无目标")?;
        let live = || {
            let s = self.0.state.lock().unwrap();
            s.active
                && s.epoch == epoch
                && s.revision == revision
                && s.last.as_ref().is_some_and(|f| f.target == t)
                && platform::front() == Some(t)
        };
        if !live() {
            return Err("目标窗口已变化".into());
        }
        let c = self
            .0
            .state
            .lock()
            .unwrap()
            .last
            .as_ref()
            .and_then(|f| f.view.controls.get(id.checked_sub(1)? as usize))
            .cloned()
            .ok_or("无目标控件")?;
        platform::dispatch(t, &c, "guide", "", |_| live()).map(|_| ())
    }
    pub(super) fn pin(&self, session: &mut Session, revision: Option<u64>) -> bool {
        let s = self.0.state.lock().unwrap();
        let Some(f) = s.last.as_ref() else {
            return false;
        };
        let key = (f.target, s.epoch);
        s.active
            && Some(s.revision) == revision
            && platform::front() == Some(f.target)
            && *session.pinned.get_or_insert(key) == key
    }
    pub fn summary(&self) -> Option<String> {
        let front = platform::front()?;
        let s = self.0.state.lock().ok()?;
        let f = s.last.as_ref()?;
        let prev = front.pid == std::process::id();
        if !s.active
            || (!prev && f.target != front)
            || f.when.elapsed() > Duration::from_secs(if prev { 60 } else { 8 })
        {
            return None;
        }
        Some(format!(
            "{} {}，焦点类型 {}，可见控件 {}{}，界面版本 {}。",
            if prev {
                "Core 唤起前的应用（历史快照）"
            } else {
                "当前界面"
            },
            json!(f.view.app),
            f.view.focus.unwrap_or("未识别"),
            f.view.controls.len(),
            if f.view.truncated { "（部分）" } else { "" },
            s.revision
        ))
    }
    pub fn inspect(&self) -> Value {
        let unavailable = || json!({"controls":[],"available":false,"note":"未获得可靠界面快照，请勿猜测控件或位置。"});
        let Some(front) = platform::front() else {
            return unavailable();
        };
        let mut s = self.0.state.lock().unwrap();
        if !s.active {
            return unavailable();
        }
        let epoch = s.epoch;
        let previous = front.pid == std::process::id();
        if !previous {
            s.request += 1;
            let id = s.request;
            self.0.wake.notify_all();
            let until = Instant::now() + Duration::from_millis(1200);
            while s.completed < id && s.epoch == epoch && !crate::core::stopped() {
                if Instant::now() >= until {
                    return unavailable();
                }
                s = self
                    .0
                    .wake
                    .wait_timeout(s, Duration::from_millis(40))
                    .unwrap()
                    .0;
            }
        }
        if s.epoch != epoch
            || !s.active
            || crate::core::stopped()
            || platform::front() != Some(front)
        {
            return unavailable();
        }
        let Some(f) = s.last.as_ref() else {
            return unavailable();
        };
        if (!previous && f.target != front)
            || !platform::valid(f.target)
            || f.when.elapsed() > Duration::from_secs(if previous { 60 } else { 3 })
        {
            return unavailable();
        }
        let mut v = json!(f.view);
        for (i, c) in v["controls"].as_array_mut().unwrap().iter_mut().enumerate() {
            c["id"] = json!(i + 1);
        }
        v["available"] = json!(true);
        v["source"] = json!(if previous {
            "before_core"
        } else {
            "foreground"
        });
        v["captured_at_ms"] = json!(f.timestamp);
        v["revision"] = json!(s.revision);
        v["rect_format"] = json!("屏幕像素 [左,上,右,下]，只用于说明布局");
        v
    }
}
impl Drop for Monitor {
    fn drop(&mut self) {
        self.set(false);
    }
}

fn clean(s: &str) -> String {
    let text:String=s.chars().filter(|c| !c.is_control() && !matches!(c,'\u{2028}'|'\u{2029}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')).take(96).collect();
    crate::core::policy::redact(text.trim())
        .chars()
        .take(48)
        .collect()
}

#[cfg(not(windows))]
mod platform {
    use super::*;
    pub fn front() -> Option<Target> {
        None
    }
    pub fn valid(_: Target) -> bool {
        false
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use crate::core::activity::{query_process, win};
    use std::cell::Cell;
    use std::collections::VecDeque;
    use std::sync::Weak;
    use windows::Win32::{
        Foundation::HWND,
        System::Com::*,
        UI::{
            Accessibility::*,
            WindowsAndMessaging::{DispatchMessageW, IsIconic, PeekMessageW, MSG, PM_REMOVE},
        },
    };

    fn target(hwnd: win::Hwnd) -> Option<Target> {
        let mut pid = 0;
        if hwnd.is_null()
            || unsafe { win::GetWindowThreadProcessId(hwnd, &mut pid) } == 0
            || pid == 0
        {
            return None;
        }
        Some(Target {
            hwnd: hwnd as usize,
            pid,
        })
    }
    pub fn front() -> Option<Target> {
        target(unsafe { win::GetForegroundWindow() })
    }
    pub fn valid(t: Target) -> bool {
        let hwnd = t.hwnd as win::Hwnd;
        target(hwnd) == Some(t)
            && unsafe { win::IsWindowVisible(hwnd) != 0 && !IsIconic(HWND(hwnd)).as_bool() }
    }

    thread_local! {static DIRTY:Cell<bool>=const{Cell::new(true)};}
    unsafe extern "system" fn event(
        _: win::Handle,
        kind: u32,
        hwnd: win::Hwnd,
        _: i32,
        _: i32,
        _: u32,
        _: u32,
    ) {
        // Out-of-context hooks run on this thread. Never traverse UIA in a callback.
        if kind == 3 || target(hwnd).is_some_and(|t| front().is_some_and(|f| f.pid == t.pid)) {
            let _ = DIRTY.try_with(|d| d.set(true));
        }
    }
    struct Hooks(Vec<win::Handle>);
    impl Hooks {
        fn install() -> Self {
            // Foreground, show/hide/reorder/focus, state/location/name changes.
            Self(
                [(3, 3), (0x8002, 0x8005), (0x800a, 0x800c)]
                    .into_iter()
                    .filter_map(|(a, b)| {
                        let h = unsafe {
                            win::SetWinEventHook(a, b, std::ptr::null_mut(), event, 0, 0, 2)
                        };
                        (!h.is_null()).then_some(h)
                    })
                    .collect(),
            )
        }
    }
    impl Drop for Hooks {
        fn drop(&mut self) {
            for h in self.0.drain(..) {
                unsafe {
                    win::UnhookWinEvent(h);
                }
            }
        }
    }

    #[allow(non_upper_case_globals)]
    fn role(id: UIA_CONTROLTYPE_ID) -> Option<(&'static str, bool)> {
        Some(match id {
            UIA_ButtonControlTypeId => ("按钮", true),
            UIA_MenuItemControlTypeId => ("菜单项", true),
            UIA_TabItemControlTypeId => ("标签页", true),
            UIA_CheckBoxControlTypeId => ("复选框", true),
            UIA_RadioButtonControlTypeId => ("单选按钮", true),
            UIA_SplitButtonControlTypeId => ("拆分按钮", true),
            UIA_HyperlinkControlTypeId => ("链接", false),
            UIA_EditControlTypeId => ("输入框", false),
            UIA_ComboBoxControlTypeId => ("组合框", false),
            UIA_SliderControlTypeId => ("滑块", false),
            UIA_SpinnerControlTypeId => ("数值框", false),
            UIA_DocumentControlTypeId => ("文档", false),
            UIA_ListControlTypeId => ("列表", false),
            UIA_TreeControlTypeId => ("树形列表", false),
            UIA_MenuBarControlTypeId => ("菜单栏", false),
            UIA_ToolBarControlTypeId => ("工具栏", false),
            _ => return None,
        })
    }
    fn properties(u: &IUIAutomation2) -> windows_core::Result<IUIAutomationCacheRequest> {
        unsafe {
            let req = u.CreateCacheRequest()?;
            for id in [
                UIA_ControlTypePropertyId,
                UIA_IsPasswordPropertyId,
                UIA_IsOffscreenPropertyId,
                UIA_IsEnabledPropertyId,
                UIA_HasKeyboardFocusPropertyId,
                UIA_BoundingRectanglePropertyId,
            ] {
                req.AddProperty(id)?;
            }
            Ok(req)
        }
    }
    // Look up focus first so a large application cannot hide the focus behind
    // hundreds of unrelated toolbar or navigation items.
    fn focus_type(
        u: &IUIAutomation2,
        req: &IUIAutomationCacheRequest,
        root: &IUIAutomationElement,
        walk: &IUIAutomationTreeWalker,
    ) -> Option<&'static str> {
        unsafe {
            let mut el = u.GetFocusedElementBuildCache(req).ok()?;
            if el.CachedIsPassword().ok()?.as_bool() || el.CachedIsOffscreen().ok()?.as_bool() {
                return None;
            }
            let id = el.CachedControlType().ok()?;
            let r = role(id).map(|v| v.0).unwrap_or("其他控件");
            for _ in 0..24 {
                if u.CompareElements(&el, root).ok()?.as_bool() {
                    return Some(r);
                }
                el = walk.GetParentElement(&el).ok()?;
            }
            None
        }
    }
    fn scan(
        u: &IUIAutomation2,
        req: &IUIAutomationCacheRequest,
        t: Target,
        active: impl Fn() -> bool,
    ) -> Option<View> {
        if !valid(t) {
            return None;
        }
        let (path, proc) = query_process(t.pid);
        if proc.is_empty() {
            return None;
        }
        let app = clean(&super::super::running::display_name(&proc, &path));
        let until = Instant::now() + Duration::from_millis(380);
        unsafe {
            let root = u.ElementFromHandle(HWND(t.hwnd as win::Hwnd)).ok()?;
            let walk = u.ControlViewWalker().ok()?;
            let bounds = root.CurrentBoundingRectangle().ok()?;
            let mut view = View {
                app,
                focus: focus_type(u, req, &root, &walk),
                controls: vec![],
                truncated: false,
            };
            let mut queue = VecDeque::from([root]);
            let mut count = 0;
            // Breadth-first traversal gives menus and toolbar controls priority.
            'tree: while let Some(parent) = queue.pop_front() {
                if !active() || front() != Some(t) {
                    return None;
                }
                if Instant::now() >= until {
                    view.truncated = true;
                    break;
                }
                let mut child = walk.GetFirstChildElementBuildCache(&parent, req);
                while let Ok(el) = child {
                    if !active() {
                        return None;
                    }
                    if count >= 240 || view.controls.len() >= 64 || Instant::now() >= until {
                        view.truncated = true;
                        break 'tree;
                    }
                    count += 1;
                    if el.CachedIsPassword().is_ok_and(|b| !b.as_bool())
                        && el.CachedIsOffscreen().is_ok_and(|b| !b.as_bool())
                    {
                        let kind = el.CachedControlType().ok().and_then(role);
                        if let (Some((r, label)), Ok(b)) = (kind, el.CachedBoundingRectangle()) {
                            if b.right > b.left
                                && b.bottom > b.top
                                && b.left < bounds.right
                                && b.top < bounds.bottom
                                && b.right > bounds.left
                                && b.bottom > bounds.top
                            {
                                let focused =
                                    el.CachedHasKeyboardFocus().is_ok_and(|v| v.as_bool());
                                if focused {
                                    view.focus = Some(r);
                                }
                                let text = if label {
                                    el.CurrentName()
                                        .ok()
                                        .map(|s| clean(&s.to_string()))
                                        .unwrap_or_default()
                                } else {
                                    String::new()
                                };
                                view.controls.push(Control {
                                    role: r,
                                    label: text,
                                    focused,
                                    enabled: el.CachedIsEnabled().is_ok_and(|v| v.as_bool()),
                                    rect: [b.left, b.top, b.right, b.bottom],
                                });
                            }
                        }
                        if !matches!(
                            kind,
                            Some((
                                "输入框" | "组合框" | "数值框" | "按钮" | "标签页" | "菜单项",
                                _
                            ))
                        ) {
                            queue.push_back(el.clone());
                        }
                    }
                    child = walk.GetNextSiblingElementBuildCache(&el, req);
                }
            }
            if !active() || front() != Some(t) {
                return None;
            }
            Some(view)
        }
    }

    pub(super) fn dispatch(
        t: Target,
        c: &Control,
        action: &str,
        text: &str,
        live: impl Fn(bool) -> bool,
    ) -> Result<Value, String> {
        use crate::core::computer as input;
        use windows::Win32::{
            Foundation::POINT,
            UI::WindowsAndMessaging::{
                GetAncestor, GetPhysicalCursorPos, SetForegroundWindow, WindowFromPhysicalPoint,
                GA_ROOT,
            },
        };
        struct Com;
        impl Drop for Com {
            fn drop(&mut self) {
                unsafe { CoUninitialize() }
            }
        }
        input::local_step(|| unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED)
                .ok()
                .map_err(|_| "无法初始化控件检查")?;
            let _com = Com;
            let u =
                CoCreateInstance::<_, IUIAutomation2>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
                    .map_err(|_| "UIA 不可用")?;
            let _ = u.SetConnectionTimeout(300);
            let _ = u.SetTransactionTimeout(250);
            let hwnd = HWND(t.hwnd as _);
            if front().is_some_and(|f| f.pid == std::process::id()) && valid(t) && live(true) {
                input::local_ready()?;
                let _ = SetForegroundWindow(hwnd);
                std::thread::sleep(Duration::from_millis(140));
            }
            let [l, top, r, b] = c.rect;
            let pt = POINT {
                x: l.midpoint(r),
                y: top.midpoint(b),
            };
            let check = || -> Result<(), String> {
                input::local_ready()?;
                if front() != Some(t) || !valid(t) {
                    return Err("前台窗口发生变化，已停止".into());
                }
                if !live(false) {
                    return Err("目标或设置变更，已停止".into());
                }
                if GetAncestor(WindowFromPhysicalPoint(pt), GA_ROOT) != hwnd {
                    return Err("目标中心被其他窗口遮挡".into());
                }
                Ok(())
            };
            check()?;
            if !live(true) {
                return Err("操作前界面已更新，请重新检查".into());
            }
            let el = u.ElementFromPoint(pt).map_err(|_| "控件不可用")?;
            let same = || -> Option<()> {
                let (role, label) = role(el.CurrentControlType().ok()?)?;
                let rect = el.CurrentBoundingRectangle().ok()?;
                if role != c.role
                    || [rect.left, rect.top, rect.right, rect.bottom] != c.rect
                    || el.CurrentIsPassword().ok()?.as_bool()
                    || el.CurrentIsOffscreen().ok()?.as_bool()
                    || !el.CurrentIsEnabled().ok()?.as_bool()
                    || (label && clean(&el.CurrentName().ok()?.to_string()) != c.label)
                {
                    return None;
                }
                Some(())
            };
            same().ok_or("目标已变化或受保护")?;
            let toggle = || {
                el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                    .ok()
                    .and_then(|p| p.CurrentToggleState().ok())
                    .map(|x| x.0)
            };
            let focused = || el.CurrentHasKeyboardFocus().is_ok_and(|f| f.as_bool());
            let only_guide = action == "guide";
            let painted = input::guide(c.rect, if only_guide { 1800 } else { 320 }, || {
                front() == Some(t) && live(true)
            });
            check()?;
            same().ok_or("目标控件已变更")?;
            if only_guide {
                painted?;
                return Ok(json!({"verified":true,"dispatched":false,"guided":true}));
            }
            if !live(true) {
                return Err("界面已变化，取消操作".into());
            }
            let old = toggle();
            check()?;
            let desired = match action {
                "check" => Some(1),
                "uncheck" => Some(0),
                _ => None,
            };
            if desired.is_some() && !matches!(old, Some(0 | 1)) {
                return Err("无法可靠判断复选框当前状态，未操作".into());
            }
            if desired.is_some() && desired == old {
                return Ok(
                    json!({"dispatched":false,"verified":true,"toggle_state":old,"note":"已是目标状态，未重复点击"}),
                );
            }
            if (action == "click" || desired.is_some()) && c.role == "复选框" && old.is_some() {
                // A checkbox can ignore a mouse hit on the blank part of its
                // rectangle. Use its own pattern once, never retry by mouse.
                let pattern = el
                    .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                    .map_err(|_| "复选框已失效")?;
                check()?;
                if toggle() != old {
                    return Err("复选框状态已变化，未操作".into());
                }
                check()?;
                pattern
                    .Toggle()
                    .map_err(|_| "无法确认切换结果，禁止自动重试")?;
            } else if action == "click" {
                input::local_move(pt.x, pt.y)?;
                std::thread::sleep(Duration::from_millis(65));
                let mut pos = POINT::default();
                same().ok_or("悬停后控件已变化")?;
                if !u
                    .ElementFromPoint(pt)
                    .and_then(|hit| u.CompareElements(&el, &hit))
                    .is_ok_and(|v| v.as_bool())
                    || GetPhysicalCursorPos(&mut pos).is_err()
                    || pos != pt
                {
                    return Err("鼠标或控件已移动，取消点击".into());
                }
                check()?;
                input::local_click()?;
            } else {
                if !focused() {
                    el.SetFocus().map_err(|_| "无法聚焦")?;
                    std::thread::sleep(Duration::from_millis(70));
                }
                for ch in text.chars() {
                    if !focused() || same().is_none() {
                        return Err("输入目标改变，可能已部分输入，禁止重试".into());
                    }
                    check()?;
                    input::local_char(ch)?;
                }
            }
            std::thread::sleep(Duration::from_millis(160));
            let still = front() == Some(t) && live(false) && same().is_some();
            let after = if still { toggle() } else { None };
            let focus = still && focused();
            let verified = match action {
                "focus" => focus,
                "check" | "uncheck" => after == desired,
                "click" => old.is_some() && after.is_some() && old != after,
                _ => false,
            };
            Ok(
                json!({"dispatched":true,"verified":verified,"focused":focus,"same_control":still,"toggle_state":after,
           "note":if verified{"已验证焦点或开关状态变化"}else{"仅确认发出输入，未确认业务结果，不要重复执行"}}),
            )
        })
    }
    pub fn run(weak: Weak<Shared>, epoch: u64) {
        unsafe {
            if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
                return;
            }
            if let Ok(u) =
                CoCreateInstance::<_, IUIAutomation2>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
            {
                let _ = u.SetConnectionTimeout(300);
                let _ = u.SetTransactionTimeout(250);
                if let Ok(req) = properties(&u) {
                    observe(weak, epoch, &u, &req);
                }
            }
            CoUninitialize();
        }
    }
    fn observe(
        weak: Weak<Shared>,
        epoch: u64,
        u: &IUIAutomation2,
        req: &IUIAutomationCacheRequest,
    ) {
        let _hooks = Hooks::install();
        let mut last = None;
        let mut next = Instant::now();
        let mut msg = MSG::default();
        while let Some(shared) = weak.upgrade() {
            unsafe {
                for _ in 0..128 {
                    if !PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        break;
                    }
                    let _ = DispatchMessageW(&msg);
                }
            }
            let front_now = front();
            let s = shared.state.lock().unwrap();
            if !s.active || s.epoch != epoch {
                return;
            }
            let request = s.request;
            let forced = request != s.completed;
            let due = last != front_now
                || forced
                || Instant::now() >= next
                    && (DIRTY.with(Cell::get)
                        || s.last
                            .as_ref()
                            .is_none_or(|f| f.when.elapsed() >= Duration::from_secs(5)));
            if !due || front_now.is_none_or(|t| t.pid == std::process::id()) {
                drop(
                    shared
                        .wake
                        .wait_timeout(s, Duration::from_millis(100))
                        .unwrap(),
                );
                continue;
            }
            drop(s);
            let Some(t) = front_now else { continue };
            last = Some(t);
            DIRTY.with(|v| v.set(false));
            let view = scan(u, req, t, || shared.state.lock().unwrap().epoch == epoch);
            let mut s = shared.state.lock().unwrap();
            if s.epoch != epoch {
                return;
            }
            if front() != Some(t) {
                continue;
            }
            if let Some(view) = view {
                if s.last
                    .as_ref()
                    .is_none_or(|f| f.target != t || f.view != view)
                {
                    s.revision += 1;
                }
                s.last = Some(Frame {
                    target: t,
                    when: Instant::now(),
                    timestamp: chrono::Utc::now().timestamp_millis(),
                    view,
                });
            } else {
                s.last = None;
            }
            s.completed = request;
            shared.wake.notify_all();
            next = Instant::now() + Duration::from_millis(600);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn controls_switch_and_label_limits() {
        let mut cfg = Map::new();
        assert!(enabled(&cfg));
        cfg.insert(KEY.into(), json!(false));
        assert!(!enabled(&cfg));
        cfg.insert(KEY.into(), json!(true));
        cfg.insert(super::super::running::KEY.into(), json!(false));
        assert!(!enabled(&cfg));
        assert_eq!(clean("a\nb\u{202e}c"), "abc");
        assert!(clean(&"长".repeat(100)).chars().count() <= 48);
        let m = Monitor::default();
        assert_eq!(m.inspect()["available"], false);
        assert!(m.summary().is_none());
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "manual local foreground check; no labels logged"]
    fn desktop_live() {
        let m = Monitor::default();
        m.set(true);
        for _ in 0..30 {
            std::thread::sleep(Duration::from_millis(400));
            if let Some(s) = m.summary() {
                println!("snapshot {}", s);
            }
        }
        let t = Instant::now();
        let v = m.inspect();
        println!(
            "available={} count={} focus={} refresh_ms={}",
            v["available"],
            v["controls"].as_array().unwrap().len(),
            v["focus"],
            t.elapsed().as_millis()
        );
        m.set(false);
        assert!(m.summary().is_none());
        assert_eq!(m.inspect()["available"], false);
        assert_eq!(v["available"], true);
    }
}

#[derive(Default)]
pub struct Session {
    seen: Option<(u64, Instant)>,
    pinned: Option<(Target, u64)>,
    approved: Option<Target>,
    blocked: bool,
    hardware: Option<u64>,
}
impl Session {
    pub fn observe(&mut self, v: &Value) {
        self.seen = v["revision"].as_u64().map(|r| (r, Instant::now()));
    }
}
fn validate_step(args: &Value) -> Result<(u64, usize, &str, &str), String> {
    let rev = args["revision"].as_u64().ok_or("缺少有效界面版本")?;
    let id = args["id"]
        .as_u64()
        .filter(|i| (1..=64).contains(i))
        .ok_or("控件编号无效")?;
    let action = args["action"].as_str().ok_or("缺少动作")?;
    let text = args["text"].as_str().unwrap_or_default();
    if !matches!(action, "click" | "type" | "focus" | "check" | "uncheck")
        || (action == "type") == text.is_empty()
        || text.chars().count() > 256
        || text.chars().any(char::is_control)
        || clean_input_secret(text)
    {
        return Err("仅支持单击、勾选、取消勾选、聚焦或输入 1–256 字的单行非敏感文本".into());
    }
    Ok((rev, id as usize - 1, action, text))
}
fn clean_input_secret(text: &str) -> bool {
    crate::core::policy::redact(text) != text
}
pub fn act(ctx: &super::tools::ToolContext, args: &Value) -> Result<Value, String> {
    let (revision, index, action, text) = validate_step(args)?;
    let mut session = ctx.local.borrow_mut();
    if session.blocked
        || !session
            .seen
            .take()
            .is_some_and(|(r, when)| r == revision && when.elapsed() < Duration::from_secs(60))
    {
        return Err("必须先在本轮检查最新控件，拒绝后禁止重试".into());
    }
    if session
        .hardware
        .is_some_and(|v| v != crate::core::computer::hardware_events())
    {
        session.blocked = true;
        if let Some(stop) = crate::core::current_stop_flag() {
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        return Err("用户已接管，已停止".into());
    }
    let m = ctx.desktop;
    let (t, epoch, c, app) = {
        let s = m.0.state.lock().unwrap();
        let f = s.last.as_ref().ok_or("无目标窗口")?;
        if !s.active || s.revision != revision || f.when.elapsed() > Duration::from_secs(60) {
            return Err("界面版本已失效".into());
        }
        (
            f.target,
            s.epoch,
            f.view.controls.get(index).ok_or("控件不存在")?.clone(),
            f.view.app.clone(),
        )
    };
    if session.pinned.is_some_and(|key| key != (t, epoch)) {
        return Err("目标窗口已变更".into());
    }
    if !c.enabled
        || (matches!(action, "check" | "uncheck") && c.role != "复选框")
        || (action == "type" && c.role != "输入框")
        || (action == "click"
            && !matches!(
                c.role,
                "按钮"
                    | "菜单项"
                    | "复选框"
                    | "标签页"
                    | "单选按钮"
                    | "输入框"
                    | "组合框"
                    | "拆分按钮"
            ))
    {
        return Err("目标控件不支持此动作".into());
    }
    let mode = super::store::cfg_str(ctx.cfg, "permission_mode");
    let allowed = || {
        let cfg = super::store::load_config(ctx.paths);
        enabled(&cfg)
            && enabled(ctx.cfg)
            && matches!(mode, "approve" | "full")
            && super::store::cfg_str(&cfg, "permission_mode") == mode
    };
    if !allowed() {
        return Err("权限或感知设置已改变".into());
    }
    let sensitive = crate::core::computer::sensitive_action(action, &json!({"intent":c.label}))
        || (action == "click" && c.label.is_empty() && c.role != "输入框");
    if sensitive || (mode == "approve" && session.approved != Some(t)) {
        let detail=format!("{} · {} {} · {} {}\n本轮同一窗口普通操作共用授权，敏感操作单独确认。动鼠标、键盘或按 Esc 接管。",app,c.role,c.label,action,text);
        if !ctx.gate.approvals.wait_decision(
            if sensitive {
                "确认单次敏感控件操作"
            } else {
                "允许本轮操作此窗口？"
            },
            &detail,
            Duration::from_secs(300),
        ) {
            session.blocked = true;
            return Err("已拒绝，禁止重试".into());
        }
        // The shell hides its approval window on a 400 ms timer.
        std::thread::sleep(Duration::from_millis(450));
        if !sensitive {
            session.approved = Some(t);
        }
    }
    if !allowed() {
        return Err("设置已变更，取消操作".into());
    }
    #[cfg(windows)]
    {
        let live = |strict: bool| {
            let s = m.0.state.lock().unwrap();
            s.active
                && s.epoch == epoch
                && (!strict || s.revision == revision)
                && s.last
                    .as_ref()
                    .is_some_and(|v| v.target == t && v.when.elapsed() < Duration::from_secs(60))
        };
        let mut result = platform::dispatch(t, &c, action, text, live).inspect_err(|_| {
            session.blocked = true;
        })?;
        session.hardware = Some(crate::core::computer::hardware_events());
        let next = m.inspect();
        result["revision_after"] = next["revision"].clone();
        result["ui_changed"] = json!(next["revision"].as_u64().map(|r| r != revision));
        Ok(result)
    }
    #[cfg(not(windows))]
    Err("仅支持 Windows".into())
}
#[test]
fn guard_local_input() {
    for (i, text) in [(0, "x"), (65, "x"), (1, ""), (1, "abc\r"), (1, "a\tb")] {
        assert!(validate_step(&json!({"id":i,"revision":1,"action":"type","text":text})).is_err());
    }
    assert!(validate_step(&json!({"id":1,"revision":1,"action":"type","text":"中文"})).is_ok());
}
