//! Deterministic local commands. Always go through the normal tool gate.
use super::{
    desktop, store,
    tools::{self, ToolContext},
};
use serde_json::{json, Value};

fn parse(raw: &str) -> Option<(&'static str, &'static str, &str)> {
    let s = raw
        .trim()
        .trim_end_matches(['。', '！', '？', '?', '!'])
        .trim();
    let s = s.strip_prefix("请").unwrap_or(s).trim();
    let s = s.strip_prefix("帮我").unwrap_or(s).trim();
    if matches!(
        s,
        "当前有哪些按钮" | "现在有哪些按钮" | "有哪些按钮" | "这个窗口有哪些按钮"
    ) {
        return Some(("list", "按钮", ""));
    }
    if matches!(s, "聚焦输入框" | "点击输入框" | "点一下输入框") {
        return Some(("focus", "输入框", ""));
    }
    if let Some(name) = s
        .strip_suffix("按钮在哪里")
        .or_else(|| s.strip_suffix("按钮在哪"))
    {
        if !name.is_empty() {
            return Some(("guide", "按钮", name.trim()));
        }
    }
    for (verb, action, role) in [
        ("指出", "guide", "按钮"),
        ("标出", "guide", "按钮"),
        ("高亮", "guide", "按钮"),
        ("取消勾选", "uncheck", "复选框"),
        ("勾选", "check", "复选框"),
        ("点击", "click", "按钮"),
        ("点一下", "click", "按钮"),
    ] {
        if let Some(name) = s.strip_prefix(verb) {
            let name = name.trim();
            if action == "click" && !name.ends_with("按钮") {
                return None;
            }
            let name = name.strip_suffix(role).unwrap_or(name).trim();
            let name = name
                .strip_prefix('“')
                .and_then(|n| n.strip_suffix('”'))
                .unwrap_or(name);
            if name.is_empty()
                || name.chars().count() > 40
                || name.contains(['，', ',', '。', '\n', '？', '?', '；', ';'])
                || ["然后", "接着", "并且", "之后", "再点"]
                    .iter()
                    .any(|x| name.contains(x))
            {
                return None;
            }
            return Some((action, role, name));
        }
    }
    None
}
fn select<'a>(controls: &'a [Value], role: &str, name: &str) -> Result<&'a Value, &'static str> {
    let mut matches = controls.iter().filter(|c| {
        c["role"] == role
            && (name.is_empty()
                || c["label"]
                    .as_str()
                    .is_some_and(|v| v.eq_ignore_ascii_case(name)))
    });
    let first = matches.next().ok_or("没有找到完全匹配的控件，未操作。")?;
    if matches.next().is_some() {
        return Err("有多个相符控件，无法唯一定位，未操作。");
    }
    if first["enabled"] != true {
        return Err("目标控件不可用，未操作。");
    }
    Ok(first)
}

type Step<'a> = (&'static str, &'static str, &'a str);
fn corrected(raw: &str) -> &str {
    let mut s = raw.trim();
    for marker in ["不对，", "不对,", "说错了，", "改成", "改为", "换成"] {
        if let Some((before, after)) = s.rsplit_once(marker) {
            if before.is_empty() || before.ends_with(['，', ',', '。']) || parse(before).is_some()
            {
                s = after.trim();
            }
        }
    }
    s
}
fn plan(raw: &str) -> Option<Vec<Step<'_>>> {
    let line = corrected(raw).trim_end_matches(['。', '！', '!']).trim();
    let line = line.strip_prefix("请").unwrap_or(line).trim();
    let line = line.strip_prefix("帮我").unwrap_or(line).trim();
    let line = line.strip_prefix("先").unwrap_or(line).trim();
    let mut steps = Vec::new();
    for part in line
        .split("然后")
        .flat_map(|v| v.split("接着"))
        .flat_map(|v| v.split("，再"))
        .flat_map(|v| v.split(",再"))
    {
        let part = part.trim().trim_end_matches(['，', ',']).trim();
        let part = part.strip_prefix("再").unwrap_or(part).trim();
        steps.push(parse(part)?);
    }
    if steps.len() > 4 || steps.len() > 1 && steps.iter().any(|v| matches!(v.0, "list" | "guide")) {
        return None;
    }
    Some(steps)
}
fn inspect(ctx: &ToolContext) -> Result<Value, String> {
    if crate::core::stopped() {
        return Err("已停止。".into());
    }
    let info = tools::execute(ctx, "inspect_desktop", &json!({}));
    let view: Value = serde_json::from_str(&info.text).unwrap_or_default();
    if !info.ok
        || view["available"] != true
        || view["source"] != "foreground"
        || !ctx
            .desktop
            .pin(&mut ctx.local.borrow_mut(), view["revision"].as_u64())
    {
        return Err("目标窗口已变化或不在前台，已停止。".into());
    }
    Ok(view)
}
fn resolve(view: &Value, step: Step) -> Result<u64, String> {
    if view["truncated"] == true {
        return Err("控件列表不完整，无法确认唯一目标。".into());
    }
    let c = select(
        view["controls"].as_array().ok_or("控件不可用。")?,
        step.1,
        step.2,
    )?;
    c["id"].as_u64().ok_or_else(|| "控件编号无效。".into())
}
pub fn run(ctx: &ToolContext, raw: &str, progress: impl Fn(&str)) -> Option<String> {
    let steps = plan(raw)?;
    Some(execute_plan(ctx, &steps, progress).unwrap_or_else(|e| e))
}
fn execute_plan(
    ctx: &ToolContext,
    steps: &[Step],
    notify: impl Fn(&str),
) -> Result<String, String> {
    if !desktop::enabled(ctx.cfg) {
        return Err("控件感知已关闭。".into());
    }
    if !matches!(steps[0].0, "list" | "guide")
        && (store::cfg_str(ctx.cfg, "permission_mode") == "chat"
            || store::cfg_i64(ctx.cfg, "max_tool_rounds", 3) == 0)
    {
        return Err("当前设置不允许操作控件。".into());
    }
    let mut view = inspect(ctx)?;
    if steps[0].0 == "list" {
        let labels: Vec<_> = view["controls"]
            .as_array()
            .ok_or("控件不可用")?
            .iter()
            .filter(|c| c["role"] == "按钮")
            .filter_map(|c| c["label"].as_str())
            .take(8)
            .collect();
        return Ok(if labels.is_empty() {
            "没有识别到带名称的按钮。".into()
        } else {
            format!("当前窗口识别到的按钮包括{}。", labels.join("、"))
        });
    }
    // Resolve the entire sequence before any side effects.
    for (i, &step) in steps.iter().enumerate() {
        if step.0 == "click" && i + 1 < steps.len() {
            return Err("普通按钮点击后无法确认结果，请将点击放在最后一步。未操作。".into());
        }
        resolve(&view, step)?;
    }
    if steps[0].0 == "guide" {
        #[cfg(windows)]
        {
            let id = resolve(&view, steps[0])?;
            notify("请看青色方框。");
            let result = ctx.desktop.highlight(
                &ctx.local.borrow(),
                view["revision"].as_u64().ok_or("缺少界面版本")?,
                id,
            );
            ctx.gate.audit.write(
                "guide_control",
                "",
                store::cfg_str(ctx.cfg, "permission_mode"),
                if result.is_ok() {
                    "shown"
                } else {
                    "interrupted"
                },
                "",
            );
            result?;
            return Ok("已标出目标，没有点击。".into());
        }
        #[cfg(not(windows))]
        return Err("仅支持 Windows".into());
    }
    let mut replies = vec![];
    for (i, &step) in steps.iter().enumerate() {
        let (action, _, name) = step;
        let progress = |reason: String| format!("{}{}", replies.join(""), reason);
        if i > 0 {
            view = inspect(ctx).map_err(&progress)?;
        }
        let id = resolve(&view, step).map_err(&progress)?;
        if crate::core::stopped() {
            return Err("已停止。".into());
        }
        if steps.len() > 1 && i < 3 {
            notify(match action {
                "check" => "正在检查勾选状态。",
                "uncheck" => "正在检查取消勾选状态。",
                "focus" => "正在定位输入框。",
                _ => "正在定位按钮。",
            });
        }
        let out = tools::execute(
            ctx,
            "act_on_control",
            &json!({"revision":view["revision"],"id":id,"action":action}),
        );
        if !out.ok {
            return Err(progress(out.text));
        }
        let result: Value = serde_json::from_str(&out.text).unwrap_or_default();
        if result["verified"] != true {
            return Err(progress(
                if result["dispatched"] == true && action == "click" {
                    format!("已点击{name}，尚未确认执行结果。")
                } else {
                    "未能确认目标状态，已停止。".into()
                },
            ));
        }
        replies.push(match action {
            "check" => format!("已确认{name}处于勾选状态。"),
            "uncheck" => format!("已确认{name}未勾选。"),
            "focus" => "已聚焦输入框。".into(),
            _ => "已确认控件状态变化。".into(),
        });
    }
    Ok(replies.join(""))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn redirected() {
        assert_eq!(
            plan("勾选自动保存，不对，改成取消勾选自动保存。").unwrap()[0].0,
            "uncheck"
        );
        assert_eq!(plan("预览按钮在哪里？").unwrap()[0].0, "guide");
        assert_eq!(plan("帮我指出预览按钮。").unwrap()[0].2, "预览");
        assert!(plan("不要改成点击预览按钮").is_none());
    }
    #[test]
    fn spoken_sequence() {
        assert_eq!(
            plan("帮我先勾选自动保存，然后点击预览按钮。")
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            plan("先取消勾选自动保存，再聚焦输入框。").unwrap()[1].0,
            "focus"
        );
        assert!(plan("先勾选自动保存，然后不要点击预览按钮").is_none());
        assert!(
            plan("聚焦输入框，然后聚焦输入框，然后聚焦输入框，然后聚焦输入框，然后聚焦输入框")
                .is_none()
        );
    }
    #[test]
    fn explicit_only() {
        assert_eq!(
            parse("请取消勾选“自动保存”复选框。"),
            Some(("uncheck", "复选框", "自动保存"))
        );
        for s in [
            "不要点击发送按钮",
            "如何点击确认按钮",
            "点击确定然后点击发送按钮",
            "点击确定",
            "勾选",
        ] {
            assert!(parse(s).is_none())
        }
    }
    #[test]
    fn ambiguous_or_disabled() {
        let c = json!({"role":"按钮","label":"确定","enabled":true});
        assert!(select(&[c.clone(), c.clone()], "按钮", "确定").is_err());
        assert!(select(&[c], "按钮", "确").is_err());
        assert!(select(&[json!({"role":"输入框","enabled":false})], "输入框", "").is_err());
    }
}
