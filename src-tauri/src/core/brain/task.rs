//! Per-request dependencies. Only user-specified alternatives can retire
//! a missing input. A successful unrelated read never clears a failure.
use super::{policy, tools};
use serde_json::Value;

#[derive(Default)]
pub struct Flow {
    fallback: Option<(String, String)>,
    missing_key: Option<String>,
    plain_requested: bool,
    fallback_text: Option<String>,
    required: Option<String>,
    read: bool,
    pending_write: bool,
    allow_initial_command: bool,
    pub last_output: Option<String>,
}

fn named_in(text: &str, path: &str) -> bool {
    let path = policy::norm(path);
    if path.is_empty() {
        return false;
    }
    let name = path.rsplit('/').next().unwrap_or("");
    let normalized = text.to_lowercase().replace('\\', "/");
    let token = if normalized.contains(":/") {
        path.as_str()
    } else {
        name
    };
    !token.is_empty()
        && normalized.match_indices(token).any(|(i, _)| {
            let part = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/');
            !normalized[..i].ends_with(part) && !normalized[i + token.len()..].starts_with(part)
        })
}
impl Flow {
    pub fn new(text: &str, last: Option<String>) -> Self {
        let text = text.to_lowercase();
        let fallback = ["不存在", "找不到", "缺失", "if missing", "if absent"]
            .iter()
            .filter_map(|p| text.split_once(p))
            .find(|(_, after)| {
                [
                    "改读", "改用", "就读", "则读", "读取", "备用", "instead", "fallback", "use ",
                ]
                .iter()
                .any(|k| after.contains(k))
            })
            .map(|(a, b)| (a.to_string(), b.to_string()));
        let required = [
            "写入",
            "write_file",
            "生成",
            "写到",
            "写出",
            "修改",
            "保存为",
            "再写",
            "then write",
        ]
        .iter()
        .flat_map(|w| text.match_indices(w))
        .filter_map(|(i, _)| {
            let before = &text[..i];
            if ["刚", "刚刚", "不", "不许", "禁止", "不要", "不得", "无需"]
                .iter()
                .any(|w| before.ends_with(w))
            {
                return None;
            }
            let pos = ["读取", "先读", "read_file", "read "]
                .iter()
                .filter_map(|w| before.find(w))
                .min()?;
            if before[..pos].ends_with("不") || before[..pos].ends_with("禁止") {
                return None;
            }
            Some((i, before[pos..].to_string()))
        })
        .min_by_key(|(i, _)| *i)
        .map(|(_, s)| {
            if ["刚生成", "刚才", "上一步", "上次", "刚写", "刚刚生成"]
                .iter()
                .any(|w| s.contains(w))
            {
                if let Some(p) = last {
                    return p;
                }
            }
            s
        });
        let allow_initial_command = ["先运行", "先执行", "先测试", "先用 run_command"]
            .iter()
            .any(|w| {
                text.find(w)
                    .is_some_and(|p| p < text.find("读取").unwrap_or(usize::MAX))
            });
        Self {
            fallback,
            required,
            allow_initial_command,
            plain_requested: [
                "只返回实际读到的内容",
                "只返回文件内容",
                "只输出文件原文",
                "只返回原文",
            ]
            .iter()
            .any(|w| text.contains(w)),
            ..Self::default()
        }
    }
    pub fn ready(&self) -> bool {
        self.read
    }
    pub fn guard(&mut self, name: &str, ready_before_batch: bool) -> Option<String> {
        if name == "run_command" && self.allow_initial_command {
            self.allow_initial_command = false;
            return None;
        }
        if !ready_before_batch
            && matches!(
                name,
                "write_file" | "apply_patch" | "run_command" | "mcp_call" | "take_over_computer"
            )
        {
            if let Some(src) = &self.required {
                self.pending_write = true;
                return Some(format!("尚未执行。用户要求先读取输入文件（{}），请先用 read_file 读取，再根据结果重新提交操作。",super::store::truncate_chars(src,200)));
            }
        }
        None
    }
    pub fn plain_answer(&self, answer: &str) -> Option<String> {
        self.fallback_text
            .as_ref()
            .filter(|s| answer.contains(s.trim()))
            .cloned()
    }
    pub fn unmet(&self) -> bool {
        self.pending_write
    }
    pub fn record(
        &mut self,
        name: &str,
        input: &Value,
        key: &str,
        out: &tools::Outcome,
    ) -> Option<String> {
        let path = input["path"].as_str().unwrap_or("");
        if out.ok
            && matches!(
                name,
                "write_file" | "apply_patch" | "run_command" | "mcp_call" | "take_over_computer"
            )
        {
            self.pending_write = false;
            if name == "write_file" {
                self.last_output = Some(path.to_string());
            }
        }
        if name != "read_file" {
            return None;
        }
        if let Some((first, second)) = &self.fallback {
            if out.missing && named_in(first, path) {
                self.missing_key = Some(key.to_string());
            }
            if out.ok
                && self.missing_key.is_some()
                && named_in(second, path)
                && !named_in(first, path)
            {
                self.read = true;
                if self.plain_requested && !out.text.is_empty() && !out.text.starts_with("[已截断")
                {
                    self.fallback_text = Some(out.text.clone());
                }
                return self.missing_key.take();
            }
        }
        if out.ok {
            if let Some(src) = &self.required {
                let specific = src.contains(":/")
                    || src.contains(":\\")
                    || src
                        .split('.')
                        .skip(1)
                        .any(|s| s.starts_with(|c: char| c.is_ascii_alphanumeric()));
                if !specific || named_in(src, path) {
                    self.read = true;
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn read(flow: &mut Flow, path: &str, ok: bool, missing: bool) -> Option<String> {
        flow.record(
            "read_file",
            &json!({"path":path}),
            path,
            &tools::Outcome {
                text: "test".into(),
                ok,
                exit: None,
                missing,
            },
        )
    }
    #[test]
    fn explicit_plain_answer_removes_wrapper() {
        let mut flow = Flow::new(
            "先读取 a.txt，若不存在就改读 b.txt，只返回实际读到的内容",
            None,
        );
        read(&mut flow, "D:/a.txt", false, true);
        read(&mut flow, "D:/b.txt", true, false);
        assert_eq!(flow.plain_answer("内容为：test").as_deref(), Some("test"));
    }
    #[test]
    fn only_declared_backup_resolves_not_found() {
        let mut f = Flow::new(
            "读取 D:/in/primary.txt，若不存在就改读 D:/in/backup.txt",
            None,
        );
        read(&mut f, "D:/in/primary.txt", false, true);
        assert_eq!(read(&mut f, "D:/other/backup.txt", true, false), None);
        assert_eq!(read(&mut f, "D:/in/backup.txt", false, true), None);
        assert_eq!(
            read(&mut f, "D:/in/backup.txt", true, false).as_deref(),
            Some("D:/in/primary.txt")
        );
    }
    #[test]
    fn unrelated_read_or_denial_does_not_resolve() {
        for (text, missing) in [
            ("读取 a.txt 和 b.txt", true),
            ("读取 a.txt，若不存在就改读 b.txt", false),
        ] {
            let mut flow = Flow::new(text, None);
            read(&mut flow, "D:/a.txt", false, missing);
            assert_eq!(read(&mut flow, "D:/b.txt", true, false), None);
        }
    }
    #[test]
    fn fresh_read_precedes_write_even_in_same_batch() {
        let mut flow = Flow::new(
            "读取刚生成的汇总文件，用 write_file 生成 answer.txt",
            Some("D:/summary.json".into()),
        );
        assert!(flow.guard("write_file", false).is_some());
        read(&mut flow, "D:/another.json", true, false);
        assert!(!flow.ready());
        read(&mut flow, "D:/summary.json", true, false);
        assert!(flow.ready());
        assert!(flow.guard("write_file", false).is_some());
        assert!(flow.guard("write_file", true).is_none());
        assert!(flow.unmet());
        flow.record(
            "write_file",
            &json!({"path":"D:/answer.txt"}),
            "write",
            &tools::Outcome {
                text: String::new(),
                ok: true,
                exit: None,
                missing: false,
            },
        );
        assert!(!flow.unmet());
    }
    #[test]
    fn readback_after_write_is_not_a_prerequisite() {
        let mut flow = Flow::new("先生成 answer.txt 再读取验证。", None);
        assert!(flow.guard("write_file", false).is_none());
    }
}
