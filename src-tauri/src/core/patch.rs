//! 事务补丁（2026-12-16 借鉴 Codex apply_patch 思路，语法与实现自创）：
//! 多文件增/改/删一次提交，任一步失败整包回滚，绝不留半成品。
//!
//! 语法（行首标记，内容行原样保留）：
//! ```text
//! === patch ===
//! --- add: D:\path\new.txt
//! +新文件第一行
//! +第二行
//! --- update: D:\path\old.txt
//! @@ 可选锚点行（原文中须唯一出现，缩小定位范围）
//!  上下文行（空格开头）
//! -删除行
//! +新增行
//! --- delete: D:\path\gone.txt
//! === end ===
//! ```
//! update 可含多个 @@ 块；每块的「上下文+删除行」序列须在原文中
//! 恰好出现一次，否则整包拒绝（防改错位置）。

use std::fs;
use std::path::{Path, PathBuf};

pub const MAX_PATCH_FILES: usize = 20;
pub const MAX_PATCH_CHARS: usize = 200_000;
const MAX_FILE_BYTES: u64 = 2_000_000;

#[derive(Debug, Clone, PartialEq)]
pub enum OpKind {
    Add,
    Update,
    Delete,
}

#[derive(Debug, Clone)]
pub struct Hunk {
    pub anchor: Option<String>,
    /// (标记, 内容)：' ' 上下文 / '-' 删除 / '+' 新增
    pub lines: Vec<(char, String)>,
}

#[derive(Debug, Clone)]
pub struct FileOp {
    pub kind: OpKind,
    pub path: String,
    pub add_lines: Vec<String>,
    pub hunks: Vec<Hunk>,
}

pub fn parse_patch(text: &str) -> Result<Vec<FileOp>, String> {
    if text.chars().count() > MAX_PATCH_CHARS {
        return Err(format!("补丁过长（上限 {MAX_PATCH_CHARS} 字符）"));
    }
    let mut lines = text.lines();
    match lines.next().map(|l| l.trim()) {
        Some("=== patch ===") => {}
        _ => return Err("补丁须以 === patch === 开头".into()),
    }
    let mut ops: Vec<FileOp> = Vec::new();
    let mut cur: Option<FileOp> = None;
    let mut cur_hunk: Option<Hunk> = None;
    let mut ended = false;

    let flush_hunk = |cur: &mut Option<FileOp>, hunk: &mut Option<Hunk>| {
        if let (Some(op), Some(h)) = (cur.as_mut(), hunk.take()) {
            op.hunks.push(h);
        }
    };
    let flush_op = |ops: &mut Vec<FileOp>, cur: &mut Option<FileOp>,
                    hunk: &mut Option<Hunk>| {
        flush_hunk(cur, hunk);
        if let Some(op) = cur.take() {
            ops.push(op);
        }
    };

    for raw in lines {
        let line = raw.trim_end_matches('\r');
        if line.trim() == "=== end ===" {
            flush_op(&mut ops, &mut cur, &mut cur_hunk);
            ended = true;
            break;
        }
        if let Some(rest) = line.strip_prefix("--- ") {
            flush_op(&mut ops, &mut cur, &mut cur_hunk);
            let (kind, path) = if let Some(p) = rest.strip_prefix("add:") {
                (OpKind::Add, p.trim())
            } else if let Some(p) = rest.strip_prefix("update:") {
                (OpKind::Update, p.trim())
            } else if let Some(p) = rest.strip_prefix("delete:") {
                (OpKind::Delete, p.trim())
            } else {
                return Err(format!("未知文件操作行: {line}"));
            };
            if path.is_empty() {
                return Err("文件操作缺少路径".into());
            }
            if ops.iter().any(|o: &FileOp| o.path.eq_ignore_ascii_case(path)) {
                return Err(format!("同一文件在补丁里出现两次: {path}"));
            }
            cur = Some(FileOp {
                kind,
                path: path.to_string(),
                add_lines: Vec::new(),
                hunks: Vec::new(),
            });
            continue;
        }
        let op = match cur.as_mut() {
            Some(o) => o,
            None => {
                if line.trim().is_empty() {
                    continue;
                }
                return Err(format!("文件操作之外的内容行: {line}"));
            }
        };
        match op.kind {
            OpKind::Add => {
                let content = line.strip_prefix('+')
                    .ok_or_else(|| format!("add 内容行须以 + 开头: {line}"))?;
                op.add_lines.push(content.to_string());
            }
            OpKind::Delete => {
                return Err("delete 操作不应带内容行".into());
            }
            OpKind::Update => {
                if let Some(anchor) = line.strip_prefix("@@") {
                    flush_hunk(&mut cur, &mut cur_hunk);
                    let anchor = anchor.trim();
                    cur_hunk = Some(Hunk {
                        anchor: if anchor.is_empty() {
                            None
                        } else {
                            Some(anchor.to_string())
                        },
                        lines: Vec::new(),
                    });
                    continue;
                }
                if cur_hunk.is_none() {
                    cur_hunk = Some(Hunk { anchor: None, lines: Vec::new() });
                }
                let mut chars = line.chars();
                let mark = chars.next().unwrap_or(' ');
                if !matches!(mark, ' ' | '-' | '+') {
                    return Err(format!("update 内容行须以空格/-/ + 开头: {line}"));
                }
                cur_hunk.as_mut().unwrap()
                    .lines.push((mark, chars.collect()));
            }
        }
    }
    if !ended {
        return Err("补丁须以 === end === 结尾".into());
    }
    if ops.is_empty() {
        return Err("补丁里没有任何文件操作".into());
    }
    if ops.len() > MAX_PATCH_FILES {
        return Err(format!("补丁文件数超上限 {MAX_PATCH_FILES}"));
    }
    for op in &ops {
        if op.kind == OpKind::Update && op.hunks.is_empty() {
            return Err(format!("update 缺少改动块: {}", op.path));
        }
    }
    Ok(ops)
}

/// 计算单个 update 后的全文；定位不唯一/找不到即报错（整包拒绝）。
fn apply_hunks(original: &str, hunks: &[Hunk], path: &str) -> Result<String, String> {
    let trailing_nl = original.ends_with('\n');
    let mut doc: Vec<String> =
        original.lines().map(|l| l.to_string()).collect();
    for hunk in hunks {
        let old_seq: Vec<&str> = hunk.lines.iter()
            .filter(|(m, _)| *m != '+')
            .map(|(_, c)| c.as_str())
            .collect();
        let new_seq: Vec<String> = hunk.lines.iter()
            .filter(|(m, _)| *m != '-')
            .map(|(_, c)| c.clone())
            .collect();
        if old_seq.is_empty() {
            return Err(format!("{path}: 改动块缺少上下文/删除行，无法定位"));
        }
        // 锚点缩小搜索范围：锚点行之后开始找
        let start = match &hunk.anchor {
            Some(a) => {
                let hits: Vec<usize> = doc.iter().enumerate()
                    .filter(|(_, l)| *l == a)
                    .map(|(i, _)| i)
                    .collect();
                match hits.len() {
                    1 => hits[0],
                    0 => return Err(format!("{path}: 锚点行找不到: {a}")),
                    _ => return Err(format!("{path}: 锚点行不唯一: {a}")),
                }
            }
            None => 0,
        };
        let mut matches = Vec::new();
        if doc.len() >= old_seq.len() {
            for i in start..=doc.len() - old_seq.len() {
                if doc[i..i + old_seq.len()].iter()
                    .map(|s| s.as_str()).eq(old_seq.iter().copied())
                {
                    matches.push(i);
                }
            }
        }
        match matches.len() {
            0 => return Err(format!(
                "{path}: 要改的原文找不到（可能已被改动），整包未执行")),
            1 => {
                let i = matches[0];
                doc.splice(i..i + old_seq.len(), new_seq);
            }
            _ => return Err(format!(
                "{path}: 要改的原文出现多次，定位不唯一，请加上下文或 @@ 锚点")),
        }
    }
    let mut out = doc.join("\n");
    if trailing_nl && !out.is_empty() {
        out.push('\n');
    }
    Ok(out)
}

struct Prepared {
    path: PathBuf,
    kind: OpKind,
    original: Option<Vec<u8>>,
    new_content: Option<Vec<u8>>,
}

/// 事务执行：先全部校验+算好新内容，再逐个落盘；任一失败回滚已写文件。
/// 返回成功摘要行列表。
pub fn apply_ops(ops: &[FileOp]) -> Result<Vec<String>, String> {
    // 阶段一：校验与准备（不写任何文件）
    let mut prepared: Vec<Prepared> = Vec::new();
    for op in ops {
        let path = PathBuf::from(&op.path);
        match op.kind {
            OpKind::Add => {
                if path.exists() {
                    return Err(format!("add 目标已存在: {}", op.path));
                }
                let mut content = op.add_lines.join("\n");
                if !content.is_empty() {
                    content.push('\n');
                }
                prepared.push(Prepared {
                    path, kind: OpKind::Add, original: None,
                    new_content: Some(content.into_bytes()),
                });
            }
            OpKind::Update | OpKind::Delete => {
                let meta = fs::metadata(&path)
                    .map_err(|_| format!("文件不存在: {}", op.path))?;
                if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
                    return Err(format!("不是普通文本文件或过大: {}", op.path));
                }
                let original = fs::read(&path)
                    .map_err(|e| format!("读取失败 {}: {e}", op.path))?;
                let new_content = if op.kind == OpKind::Update {
                    let text = String::from_utf8(original.clone())
                        .map_err(|_| format!("不是 UTF-8 文本: {}", op.path))?;
                    Some(apply_hunks(&text, &op.hunks, &op.path)?.into_bytes())
                } else {
                    None
                };
                prepared.push(Prepared {
                    path, kind: op.kind.clone(),
                    original: Some(original), new_content,
                });
            }
        }
    }
    // 阶段二：落盘（写临时文件再改名），失败回滚
    let mut done: Vec<usize> = Vec::new();
    let commit = |prepared: &[Prepared], done: &mut Vec<usize>|
        -> Result<Vec<String>, String> {
        let mut summary = Vec::new();
        // 先增改、后删除：删除放最后，失败时少回滚
        let order: Vec<usize> = (0..prepared.len())
            .filter(|&i| prepared[i].kind != OpKind::Delete)
            .chain((0..prepared.len())
                .filter(|&i| prepared[i].kind == OpKind::Delete))
            .collect();
        for i in order {
            let p = &prepared[i];
            match &p.new_content {
                Some(bytes) => {
                    if let Some(parent) = p.path.parent() {
                        if !parent.as_os_str().is_empty() {
                            fs::create_dir_all(parent).map_err(|e| {
                                format!("创建目录失败 {}: {e}", p.path.display())
                            })?;
                        }
                    }
                    let tmp = tmp_path(&p.path);
                    fs::write(&tmp, bytes).map_err(|e| {
                        format!("写入失败 {}: {e}", p.path.display())
                    })?;
                    // Windows 改名不能覆盖已存在文件：先删原文件再改名，
                    // 原内容已在内存备份，失败可回滚。
                    if p.path.exists() {
                        fs::remove_file(&p.path).map_err(|e| {
                            let _ = fs::remove_file(&tmp);
                            format!("替换失败 {}: {e}", p.path.display())
                        })?;
                    }
                    fs::rename(&tmp, &p.path).map_err(|e| {
                        format!("落盘失败 {}: {e}", p.path.display())
                    })?;
                    summary.push(format!(
                        "{} {}（{} 字节）",
                        if p.kind == OpKind::Add { "新增" } else { "修改" },
                        p.path.display(), bytes.len()));
                }
                None => {
                    fs::remove_file(&p.path).map_err(|e| {
                        format!("删除失败 {}: {e}", p.path.display())
                    })?;
                    summary.push(format!("删除 {}", p.path.display()));
                }
            }
            done.push(i);
        }
        Ok(summary)
    };
    match commit(&prepared, &mut done) {
        Ok(summary) => Ok(summary),
        Err(e) => {
            // 回滚已完成项：恢复原内容 / 删掉新增文件
            let mut rollback_errors = Vec::new();
            for &i in done.iter().rev() {
                let p = &prepared[i];
                let r = match &p.original {
                    Some(bytes) => fs::write(&p.path, bytes),
                    None => fs::remove_file(&p.path),
                };
                if let Err(re) = r {
                    rollback_errors.push(format!("{}: {re}", p.path.display()));
                }
            }
            if rollback_errors.is_empty() {
                Err(format!("{e}（已整包回滚，未留下半成品）"))
            } else {
                Err(format!(
                    "{e}（回滚部分失败: {}）", rollback_errors.join("；")))
            }
        }
    }
}

fn tmp_path(path: &Path) -> PathBuf {
    let name = path.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "patch".into());
    path.with_file_name(format!(".{name}.core-patch-tmp-{}", std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "core-patch-test-{}-{tag}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parse_and_apply_multi_file() {
        let dir = tmpdir("multi");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        let c = dir.join("c.txt");
        fs::write(&a, "one\ntwo\nthree\n").unwrap();
        fs::write(&c, "gone\n").unwrap();
        let patch = format!(
            "=== patch ===\n--- update: {}\n one\n-two\n+TWO\n three\n\
             --- add: {}\n+hello\n+world\n--- delete: {}\n=== end ===\n",
            a.display(), b.display(), c.display());
        let ops = parse_patch(&patch).unwrap();
        assert_eq!(ops.len(), 3);
        let summary = apply_ops(&ops).unwrap();
        assert_eq!(summary.len(), 3);
        assert_eq!(fs::read_to_string(&a).unwrap(), "one\nTWO\nthree\n");
        assert_eq!(fs::read_to_string(&b).unwrap(), "hello\nworld\n");
        assert!(!c.exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn failure_rolls_back_whole_package() {
        let dir = tmpdir("rollback");
        let a = dir.join("a.txt");
        fs::write(&a, "keep\n").unwrap();
        // 第二个文件定位失败 -> 第一个文件不应被改
        let patch = format!(
            "=== patch ===\n--- update: {}\n-keep\n+changed\n\
             --- update: {}\n-nope\n+yep\n=== end ===\n",
            a.display(), dir.join("missing.txt").display());
        let ops = parse_patch(&patch).unwrap();
        assert!(apply_ops(&ops).is_err());
        assert_eq!(fs::read_to_string(&a).unwrap(), "keep\n");
        // 原文不唯一也整包拒绝
        fs::write(&a, "dup\ndup\n").unwrap();
        let patch = format!(
            "=== patch ===\n--- update: {}\n-dup\n+one\n=== end ===\n",
            a.display());
        let ops = parse_patch(&patch).unwrap();
        assert!(apply_ops(&ops).is_err());
        assert_eq!(fs::read_to_string(&a).unwrap(), "dup\ndup\n");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn parse_rejects_bad_syntax() {
        assert!(parse_patch("hello").is_err());
        assert!(parse_patch("=== patch ===\n--- add: D:\\x.txt\nno-plus\n=== end ===").is_err());
        assert!(parse_patch("=== patch ===\n--- add: D:\\x.txt\n+a\n").is_err());
    }
}
