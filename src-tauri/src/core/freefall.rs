//! Freefall/OpenDive 借鉴层（2026-12-16，MIT 架构借鉴重写）：
//! 部分转写完整性判断、离线决策启发式、变化帧/settle、UIA 编号定位、
//! 逐行流式命令解析、接管模式（dry-run/guide/background/drive）。
//! 不搬 Gemini Live/OpenAI Realtime 常连：免费额度烧穿（见研究报告）。
//! 本模块纯逻辑，云端可测；Windows 专属采集在 computer.rs，待真机验。

use serde_json::Value;

// ---------------------------------------------------------- 离线决策

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Risk {
    Low,
    Sensitive,
    Dangerous,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Decision {
    /// 是不是对 Core 说的（唤醒词/命令式/问句；纯语气词否）
    pub addressed: bool,
    /// 请求是否完整到可以开工（不等 VAD 断句）
    pub complete: bool,
    pub risk: Risk,
    /// 判断依据（日志用）
    pub reason: &'static str,
}

const FILLER_ONLY: &[&str] = &["嗯", "啊", "哦", "额", "呃", "那个", "就是", "然后"];
const INCOMPLETE_ENDINGS: &[&str] = &[
    "的", "和", "跟", "把", "给", "在", "是", "我想", "我要", "帮我", "然后", "还有",
    "就是", "那个", "如果", "因为", "所以", "但是", "或者", "还是", "去", "到",
];
const COMPLETE_ENDINGS: &[&str] = &[
    "吗", "呢", "吧", "了", "谢谢", "好吗", "行吗", "可以吗", "怎么样", "多少",
    "几点", "在哪", "是什么", "为什么", "怎么", "？", "?", "。", "！", "!",
];
const IMPERATIVES: &[&str] = &[
    "打开", "关掉", "关闭", "启动", "运行", "查", "搜索", "找", "告诉", "念", "读",
    "写", "记", "提醒", "播放", "暂停", "停止", "发送", "发给", "点", "输入", "打字",
    "截图", "看一下", "看看", "帮我", "请", "麻烦", "切换", "调到", "改成", "换成",
];
const SENSITIVE_WORDS: &[&str] = &[
    "发送", "删除", "删掉", "支付", "付款", "转账", "购买", "下单", "提交", "发布",
    "卸载", "注销", "密码", "验证码",
];
const DANGEROUS_WORDS: &[&str] = &[
    "格式化", "删系统", "清空硬盘", "关机", "重启电脑", "注册表", "rm -rf", "del /",
];

pub fn risk_level(text: &str) -> Risk {
    if DANGEROUS_WORDS.iter().any(|w| text.contains(w)) {
        Risk::Dangerous
    } else if SENSITIVE_WORDS.iter().any(|w| text.contains(w)) {
        Risk::Sensitive
    } else {
        Risk::Low
    }
}

/// 部分转写评估：silence_ms 为最后音节后静默时长。
/// 完整且静默 ≥350ms 即可提前开工，省掉 VAD 1s 断句等待；
/// 不完整一律等（宁可慢，不可抢话误执行）。
pub fn assess_partial(text: &str, silence_ms: u64) -> Decision {
    let t = text.trim().trim_end_matches(['，', ',', '、']);
    let risk = risk_level(t);
    if t.is_empty() || FILLER_ONLY.contains(&t) {
        return Decision { addressed: false, complete: false, risk, reason: "语气词/空" };
    }
    let chars = t.chars().count();
    if INCOMPLETE_ENDINGS.iter().any(|e| t.ends_with(e)) && chars < 12 {
        return Decision { addressed: true, complete: false, risk, reason: "句尾未完" };
    }
    let ends_complete = COMPLETE_ENDINGS.iter().any(|e| t.ends_with(e));
    let imperative = IMPERATIVES.iter().any(|v| t.contains(v));
    // 命令式短句（打开微信/查一下天气）：有动词+宾语且静默够即可开工
    if imperative && chars >= 4 && silence_ms >= 350 {
        return Decision { addressed: true, complete: true, risk, reason: "命令式完整" };
    }
    if ends_complete && chars >= 3 && silence_ms >= 350 {
        return Decision { addressed: true, complete: true, risk, reason: "问句/句末完整" };
    }
    if chars >= 10 && silence_ms >= 700 {
        return Decision { addressed: true, complete: true, risk, reason: "长句+长静默" };
    }
    Decision { addressed: true, complete: false, risk, reason: "等待更多" }
}

/// 计划过期：动作计划生成后超过 ttl 未执行，屏幕可能已变，须重看。
pub fn plan_stale(created_ms: u64, now_ms: u64, ttl_ms: u64) -> bool {
    now_ms.saturating_sub(created_ms) > ttl_ms
}

// ---------------------------------------------------------- 变化帧/settle

/// 灰度缩略图（变化检测用，不上传）。rgb 为 RGB24。
pub fn gray_thumb(rgb: &[u8], w: u32, h: u32, tw: u32, th: u32) -> Vec<u8> {
    if w == 0 || h == 0 || tw == 0 || th == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity((tw * th) as usize);
    for ty in 0..th {
        let sy = (u64::from(ty) * u64::from(h) / u64::from(th)).min(u64::from(h - 1)) as usize;
        for tx in 0..tw {
            let sx = (u64::from(tx) * u64::from(w) / u64::from(tw)).min(u64::from(w - 1)) as usize;
            let i = (sy * w as usize + sx) * 3;
            if i + 2 < rgb.len() {
                let g = (u32::from(rgb[i]) * 30 + u32::from(rgb[i + 1]) * 59
                    + u32::from(rgb[i + 2]) * 11)
                    / 100;
                out.push(g as u8);
            } else {
                out.push(0);
            }
        }
    }
    out
}

/// 两帧差异比例 0..1（像素灰度差 >24 计变化）。尺寸不同视为全变。
pub fn frame_diff_ratio(a: &[u8], b: &[u8]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 1.0;
    }
    let changed = a
        .iter()
        .zip(b.iter())
        .filter(|(x, y)| x.abs_diff(**y) > 24)
        .count();
    changed as f32 / a.len() as f32
}

/// settle 判定：连续两帧差异 < 阈值 = 屏幕静止，可以截图回传。
#[derive(Default)]
pub struct SettleTracker {
    prev: Vec<u8>,
    stable_polls: u32,
}

impl SettleTracker {
    pub fn new() -> Self {
        Self::default()
    }
    /// 喂一帧缩略图，返回是否已静止（需连续 2 次低差异）。
    pub fn feed(&mut self, thumb: &[u8]) -> bool {
        if self.prev.is_empty() {
            self.prev = thumb.to_vec();
            return false;
        }
        let diff = frame_diff_ratio(&self.prev, thumb);
        self.prev = thumb.to_vec();
        if diff < 0.002 {
            self.stable_polls += 1;
        } else {
            self.stable_polls = 0;
        }
        self.stable_polls >= 2
    }
}

// ---------------------------------------------------------- UIA 编号定位

#[derive(Clone, Debug, PartialEq)]
pub struct UiaElement {
    pub id: usize,
    pub name: String,
    pub control_type: String,
    /// 物理像素矩形 (x, y, w, h)
    pub rect: (i32, i32, i32, i32),
    pub is_password: bool,
}

impl UiaElement {
    /// 中心点归一化到 0-999（与 CU 坐标同口径）。
    pub fn center_norm(&self, phys_w: u32, phys_h: u32) -> (i64, i64) {
        let cx = f64::from(self.rect.0) + f64::from(self.rect.2) / 2.0;
        let cy = f64::from(self.rect.1) + f64::from(self.rect.3) / 2.0;
        let nx = if phys_w > 1 { cx / f64::from(phys_w - 1) * 999.0 } else { 0.0 };
        let ny = if phys_h > 1 { cy / f64::from(phys_h - 1) * 999.0 } else { 0.0 };
        (nx.round().clamp(0.0, 999.0) as i64, ny.round().clamp(0.0, 999.0) as i64)
    }
}

/// 解析 UIA 采集脚本输出的 JSON 数组；密码字段/无名无类型/零面积丢弃，
/// 编号从 1 起，上限 cap 个（防提示词爆炸）。
pub fn parse_uia_json(raw: &str, cap: usize) -> Vec<UiaElement> {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw.trim()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for it in items {
        if out.len() >= cap {
            break;
        }
        let is_password = it.get("isPassword").and_then(Value::as_bool).unwrap_or(false);
        if is_password {
            continue;
        }
        let name = it.get("name").and_then(Value::as_str).unwrap_or("").trim().to_string();
        let control_type = it
            .get("controlType")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let g = |k: &str| it.get(k).and_then(Value::as_i64).unwrap_or(0) as i32;
        let rect = (g("x"), g("y"), g("w"), g("h"));
        if rect.2 <= 0 || rect.3 <= 0 || (name.is_empty() && control_type.is_empty()) {
            continue;
        }
        out.push(UiaElement {
            id: out.len() + 1,
            name: name.chars().take(60).collect(),
            control_type,
            rect,
            is_password: false,
        });
    }
    out
}

/// 给模型的编号清单：[#3] Button「发送」center=(812,940)
pub fn format_uia_for_prompt(elements: &[UiaElement], phys_w: u32, phys_h: u32) -> String {
    if elements.is_empty() {
        return String::new();
    }
    let mut s = String::from(
        "Foreground window UI elements (prefer clicking these exact centers over guessing coordinates):\n",
    );
    for e in elements {
        let (cx, cy) = e.center_norm(phys_w, phys_h);
        s.push_str(&format!(
            "[#{}] {}「{}」center=({},{})\n",
            e.id, e.control_type, e.name, cx, cy
        ));
    }
    s
}

pub fn resolve_element<'a>(elements: &'a [UiaElement], id: usize) -> Option<&'a UiaElement> {
    elements.iter().find(|e| e.id == id)
}

// ---------------------------------------------------------- 逐行流式命令

#[derive(Clone, Debug, PartialEq)]
pub enum StreamAction {
    Click { x: i64, y: i64 },
    DoubleClick { x: i64, y: i64 },
    RightClick { x: i64, y: i64 },
    Move { x: i64, y: i64 },
    Type(String),
    PressKey(String),
    Hotkey(Vec<String>),
    Scroll { x: i64, y: i64, dy: i64 },
    Wait(f64),
    ClickElement(usize),
}

/// 解析一行流式命令（Freefall 逐行执行口径）：
/// click 500 300 / type 你好 / press enter / hotkey ctrl+s /
/// scroll 500 500 -3 / wait 1 / element 3
pub fn parse_action_line(line: &str) -> Option<StreamAction> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let mut parts = line.splitn(2, char::is_whitespace);
    let cmd = parts.next()?.to_lowercase();
    let rest = parts.next().unwrap_or("").trim();
    let nums: Vec<i64> = rest
        .split_whitespace()
        .filter_map(|p| p.parse::<i64>().ok())
        .collect();
    match cmd.as_str() {
        "click" if nums.len() >= 2 => Some(StreamAction::Click { x: nums[0], y: nums[1] }),
        "double_click" | "doubleclick" if nums.len() >= 2 => {
            Some(StreamAction::DoubleClick { x: nums[0], y: nums[1] })
        }
        "right_click" | "rightclick" if nums.len() >= 2 => {
            Some(StreamAction::RightClick { x: nums[0], y: nums[1] })
        }
        "move" if nums.len() >= 2 => Some(StreamAction::Move { x: nums[0], y: nums[1] }),
        "type" if !rest.is_empty() => Some(StreamAction::Type(rest.to_string())),
        "press" | "press_key" if !rest.is_empty() => {
            Some(StreamAction::PressKey(rest.to_string()))
        }
        "hotkey" if !rest.is_empty() => Some(StreamAction::Hotkey(
            rest.split('+').map(|k| k.trim().to_string()).filter(|k| !k.is_empty()).collect(),
        )),
        "scroll" if nums.len() >= 3 => {
            Some(StreamAction::Scroll { x: nums[0], y: nums[1], dy: nums[2] })
        }
        "wait" => rest
            .parse::<f64>()
            .ok()
            .map(|s| StreamAction::Wait(s.clamp(0.0, 10.0))),
        "element" | "click_element" => nums
            .first()
            .and_then(|n| usize::try_from(*n).ok())
            .map(StreamAction::ClickElement),
        _ => None,
    }
}

/// 流式行缓冲：模型边生成边喂，整行一到立即吐出执行，不等整批。
#[derive(Default)]
pub struct LineBuffer {
    buf: String,
}

impl LineBuffer {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn push(&mut self, chunk: &str) -> Vec<StreamAction> {
        self.buf.push_str(chunk);
        let mut out = Vec::new();
        while let Some(pos) = self.buf.find('\n') {
            let line: String = self.buf.drain(..=pos).collect();
            if let Some(a) = parse_action_line(&line) {
                out.push(a);
            }
        }
        out
    }
    pub fn flush(&mut self) -> Vec<StreamAction> {
        let rest = std::mem::take(&mut self.buf);
        parse_action_line(&rest).into_iter().collect()
    }
}

// ---------------------------------------------------------- 接管模式

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TakeoverMode {
    /// 真鼠标键盘（现行）
    Drive,
    /// 只演练：记录将执行的动作，不真动
    DryRun,
    /// 只指不点：移动鼠标到目标，不点击/打字（教学）
    Guide,
    /// 后台 UIA Invoke 优先，不抢鼠标；无编号元素时回退 Drive
    Background,
}

impl TakeoverMode {
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_lowercase().as_str() {
            "dry-run" | "dryrun" | "dry_run" => Self::DryRun,
            "guide" => Self::Guide,
            "background" => Self::Background,
            _ => Self::Drive,
        }
    }
    /// 该模式下动作是否真执行（guide 只允许 move）。
    pub fn allows(&self, action_name: &str) -> bool {
        match self {
            Self::Drive | Self::Background => true,
            Self::DryRun => false,
            Self::Guide => action_name == "move",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_complete_imperative() {
        assert!(assess_partial("打开微信", 400).complete);
        assert!(!assess_partial("打开微信", 100).complete);
        assert!(!assess_partial("帮我把", 900).complete);
        assert!(!assess_partial("嗯", 900).addressed);
        assert!(assess_partial("今天天气怎么样", 400).complete);
        assert!(!assess_partial("我想", 900).complete);
    }

    #[test]
    fn risk_and_stale() {
        assert_eq!(risk_level("把钱转给张三，转账"), Risk::Sensitive);
        assert_eq!(risk_level("格式化硬盘"), Risk::Dangerous);
        assert!(plan_stale(0, 10_000, 5_000));
        assert!(!plan_stale(9_000, 10_000, 5_000));
    }

    #[test]
    fn frame_diff_and_settle() {
        let a = vec![0u8; 100];
        let mut b = a.clone();
        b[0] = 200;
        assert!((frame_diff_ratio(&a, &b) - 0.01).abs() < 0.001);
        let mut st = SettleTracker::new();
        assert!(!st.feed(&a));
        assert!(!st.feed(&a));
        assert!(st.feed(&a));
        assert!(!st.feed(&vec![255u8; 100]));
    }

    #[test]
    fn uia_parse_filters_password() {
        let raw = r#"[
          {"name":"发送","controlType":"Button","x":100,"y":200,"w":80,"h":40,"isPassword":false},
          {"name":"密码","controlType":"Edit","x":0,"y":0,"w":100,"h":30,"isPassword":true},
          {"name":"","controlType":"","x":0,"y":0,"w":10,"h":10}
        ]"#;
        let els = parse_uia_json(raw, 80);
        assert_eq!(els.len(), 1);
        assert_eq!(els[0].id, 1);
        assert_eq!(els[0].center_norm(1000, 1000), (140, 220));
        assert!(format_uia_for_prompt(&els, 1000, 1000).contains("[#1]"));
        assert!(resolve_element(&els, 1).is_some());
    }

    #[test]
    fn stream_lines() {
        let mut lb = LineBuffer::new();
        let acts = lb.push("click 500 300\ntype 你好世");
        assert_eq!(acts, vec![StreamAction::Click { x: 500, y: 300 }]);
        let acts = lb.push("界\nelement 3\n");
        assert_eq!(
            acts,
            vec![StreamAction::Type("你好世界".into()), StreamAction::ClickElement(3)]
        );
        assert_eq!(parse_action_line("hotkey ctrl+s"), Some(StreamAction::Hotkey(vec!["ctrl".into(), "s".into()])));
    }

    #[test]
    fn modes() {
        assert_eq!(TakeoverMode::from_str("guide"), TakeoverMode::Guide);
        assert!(TakeoverMode::Guide.allows("move"));
        assert!(!TakeoverMode::Guide.allows("click"));
        assert!(!TakeoverMode::DryRun.allows("click"));
        assert!(TakeoverMode::Drive.allows("click"));
    }
}
