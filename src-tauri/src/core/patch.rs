//! 事务式文本补丁（本地 Codex 独立实现，富江审计整合 2026-12-16）。
//! 语法自创：=== patch === / --- add|update|delete: 路径 / @@ 锚点块。
//!
//! 本模块只使用标准库。apply_ops 先读取并检查全部目标，在内存中算出完整
//! 结果，之后才写磁盘。写入时先在目标目录生成临时文件，再改名；Windows 的
//! 改名不能覆盖已有文件，所以替换已有文件前会先删除目标。原始字节保留在
//! 内存中，用于失败时恢复。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

pub const MAX_PATCH_FILES: usize = 20;
pub const MAX_PATCH_CHARS: usize = 200_000;

const MAX_TEXT_FILE_BYTES: u64 = 2 * 1024 * 1024;
const PATCH_BEGIN: &str = "=== patch ===";
const PATCH_END: &str = "=== end ===";

static TEMP_SEQUENCE: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone, PartialEq)]
pub enum OpKind {
    Add,
    Update,
    Delete,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hunk {
    pub anchor: Option<String>,
    pub lines: Vec<(char, String)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FileOp {
    pub kind: OpKind,
    pub path: String,
    pub add_lines: Vec<String>,
    pub hunks: Vec<Hunk>,
}

/// 解析完整补丁。文件头、正文和结束标记之外的任何文本都视为语法错误。
pub fn parse_patch(text: &str) -> Result<Vec<FileOp>, String> {
    let char_count = text.chars().count();
    if char_count > MAX_PATCH_CHARS {
        return Err(format!(
            "补丁过长：{} 个字符，上限为 {}",
            char_count, MAX_PATCH_CHARS
        ));
    }

    let lines: Vec<&str> = text.lines().collect();
    if lines.first().copied() != Some(PATCH_BEGIN) {
        return Err(format!("补丁必须以 {} 开头", PATCH_BEGIN));
    }

    let mut ops = Vec::new();
    let mut index = 1usize;
    let mut found_end = false;

    while index < lines.len() {
        if lines[index] == PATCH_END {
            found_end = true;
            index += 1;
            break;
        }

        let (kind, path) = parse_file_header(lines[index], index + 1)?;
        if ops.len() >= MAX_PATCH_FILES {
            return Err(format!("补丁包含的文件超过上限 {}", MAX_PATCH_FILES));
        }
        index += 1;

        let mut add_lines = Vec::new();
        let mut hunks: Vec<Hunk> = Vec::new();

        while index < lines.len() && !is_boundary(lines[index]) {
            let line_number = index + 1;
            let line = lines[index];

            match kind {
                OpKind::Add => {
                    if let Some(content) = line.strip_prefix('+') {
                        add_lines.push(content.to_owned());
                    } else {
                        return Err(syntax(line_number, "add 文件正文的每一行都必须以 + 开头"));
                    }
                }
                OpKind::Update => {
                    if line == "@@" || line.starts_with("@@ ") {
                        if let Some(previous) = hunks.last() {
                            if previous.lines.is_empty() {
                                return Err(syntax(line_number, "上一个 @@ 块没有正文"));
                            }
                        }
                        let anchor = if line == "@@" {
                            None
                        } else {
                            Some(line[3..].to_owned())
                        };
                        hunks.push(Hunk {
                            anchor,
                            lines: Vec::new(),
                        });
                    } else {
                        let Some(hunk) = hunks.last_mut() else {
                            return Err(syntax(line_number, "update 正文必须从 @@ 锚点行开始"));
                        };
                        let marker = line.chars().next();
                        if !matches!(marker, Some(' ' | '-' | '+')) {
                            return Err(syntax(
                                line_number,
                                "update 正文行必须以空格、- 或 + 开头",
                            ));
                        }
                        hunk.lines.push((marker.unwrap(), line[1..].to_owned()));
                    }
                }
                OpKind::Delete => {
                    return Err(syntax(line_number, "delete 文件头之后不能有正文"));
                }
            }
            index += 1;
        }

        match kind {
            OpKind::Update if hunks.is_empty() => {
                return Err(format!("第 {} 行的 update 没有 @@ 块", index));
            }
            OpKind::Update if hunks.last().map_or(false, |h| h.lines.is_empty()) => {
                return Err(format!("第 {} 行的 update 包含空的 @@ 块", index));
            }
            _ => {}
        }

        ops.push(FileOp {
            kind,
            path,
            add_lines,
            hunks,
        });
        if index == lines.len() {
            break;
        }
    }

    if !found_end {
        return Err(format!("补丁缺少结束标记 {}", PATCH_END));
    }
    if index != lines.len() {
        return Err(syntax(index + 1, "=== end === 之后不能有其他内容"));
    }

    validate_ops(ops)
}

/// 执行整包操作。只有全部文件和全部修改都通过检查才会开始写盘。
pub fn apply_ops(ops: &[FileOp]) -> Result<Vec<String>, String> {
    let ops = validate_ops(ops.to_vec())?;
    let prepared = prepare_all(&ops)?;
    commit_all(prepared)
}

fn syntax(line: usize, message: &str) -> String {
    format!("补丁语法错误（第 {} 行）：{}", line, message)
}

fn parse_file_header(line: &str, line_number: usize) -> Result<(OpKind, String), String> {
    let candidates = [
        ("--- add: ", OpKind::Add),
        ("--- update: ", OpKind::Update),
        ("--- delete: ", OpKind::Delete),
    ];

    for (prefix, kind) in candidates {
        if let Some(path) = line.strip_prefix(prefix) {
            let path = path.trim();
            if path.is_empty() {
                return Err(syntax(line_number, "文件路径不能为空"));
            }
            return Ok((kind, path.to_owned()));
        }
    }

    if line.starts_with("--- ") {
        Err(syntax(
            line_number,
            "未知文件操作，只支持 add、update 和 delete",
        ))
    } else {
        Err(syntax(line_number, "此处应为 add、update 或 delete 文件头"))
    }
}

fn is_boundary(line: &str) -> bool {
    line == PATCH_END
        || line.starts_with("--- add: ")
        || line.starts_with("--- update: ")
        || line.starts_with("--- delete: ")
        || line.starts_with("--- ")
}

/// apply_ops 也可能收到手工构造的 FileOp，因此不能只依赖解析器检查形状。
fn validate_ops(mut ops: Vec<FileOp>) -> Result<Vec<FileOp>, String> {
    if ops.len() > MAX_PATCH_FILES {
        return Err(format!("补丁包含的文件超过上限 {}", MAX_PATCH_FILES));
    }

    let mut characters = 0usize;
    for op in &ops {
        checked_add_chars(&mut characters, &op.path)?;
        for line in &op.add_lines {
            checked_add_chars(&mut characters, line)?;
        }
        for hunk in &op.hunks {
            if let Some(anchor) = &hunk.anchor {
                checked_add_chars(&mut characters, anchor)?;
            }
            for (marker, line) in &hunk.lines {
                characters = characters.saturating_add(1);
                checked_add_chars(&mut characters, line)?;
                if !matches!(marker, ' ' | '-' | '+') {
                    return Err(format!("补丁包含未知正文标记 {}", marker));
                }
            }
        }
    }

    let mut seen = Vec::<String>::with_capacity(ops.len());
    for op in &ops {
        if op.path.trim().is_empty() {
            return Err("补丁包含空文件路径".to_owned());
        }
        let key = path_key(Path::new(&op.path))?;
        if seen.iter().any(|existing| existing == &key) {
            return Err(format!("同一文件在补丁中出现多次：{}", op.path));
        }
        seen.push(key);

        match op.kind {
            OpKind::Add => {
                if !op.hunks.is_empty() {
                    return Err(format!("add 操作不能包含补丁块：{}", op.path));
                }
            }
            OpKind::Update => {
                if !op.add_lines.is_empty() || op.hunks.is_empty() {
                    return Err(format!(
                        "update 操作缺少 @@ 块或含有非法 add 正文：{}",
                        op.path
                    ));
                }
                for hunk in &op.hunks {
                    if hunk.lines.is_empty()
                        || hunk
                            .lines
                            .iter()
                            .any(|(marker, _)| !matches!(marker, ' ' | '-' | '+'))
                    {
                        return Err(format!("update 包含空块或未知正文标记：{}", op.path));
                    }
                }
            }
            OpKind::Delete => {
                if !op.add_lines.is_empty() || !op.hunks.is_empty() {
                    return Err(format!("delete 操作不能包含正文：{}", op.path));
                }
            }
        }
    }

    Ok(std::mem::take(&mut ops))
}

fn checked_add_chars(total: &mut usize, value: &str) -> Result<(), String> {
    *total = total.saturating_add(value.chars().count());
    if *total > MAX_PATCH_CHARS {
        return Err(format!("补丁正文过长，超过上限 {} 个字符", MAX_PATCH_CHARS));
    }
    Ok(())
}

/// 不访问磁盘也能检查新增文件。Windows 路径不区分大小写，斜杠、点号和
/// 上级目录标记也不能让同一路径绕过重复检查。
fn path_key(path: &Path) -> Result<String, String> {
    if path.file_name().is_none() {
        return Err(format!("路径没有文件名：{}", path.display()));
    }

    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = matches!(
                    normalized.components().next_back(),
                    Some(Component::Normal(_))
                );
                if can_pop {
                    normalized.pop();
                } else if !normalized.has_root() {
                    normalized.push("..");
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }

    Ok(normalized
        .to_string_lossy()
        .replace('/', "\\")
        .to_lowercase())
}

#[derive(Debug)]
enum PreparedKind {
    Add {
        content: Vec<u8>,
    },
    Update {
        new_content: Vec<u8>,
        original: Vec<u8>,
    },
    Delete {
        original: Vec<u8>,
    },
}

#[derive(Debug)]
struct PreparedOp {
    path: PathBuf,
    display_path: String,
    kind: PreparedKind,
}

impl PreparedOp {
    fn summary(&self) -> String {
        let action = match self.kind {
            PreparedKind::Add { .. } => "add",
            PreparedKind::Update { .. } => "update",
            PreparedKind::Delete { .. } => "delete",
        };
        format!("{}: {}", action, self.display_path)
    }
}

fn prepare_all(ops: &[FileOp]) -> Result<Vec<PreparedOp>, String> {
    let mut prepared = Vec::with_capacity(ops.len());

    for op in ops {
        let path = PathBuf::from(&op.path);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(format!("无法检查 {}：{}", op.path, error)),
        };

        match op.kind {
            OpKind::Add => {
                if metadata.is_some() {
                    return Err(format!("add 目标已经存在：{}", op.path));
                }
                let parent = usable_parent(&path);
                match fs::metadata(parent) {
                    Ok(meta) if meta.is_dir() => {}
                    Ok(_) => return Err(format!("add 目标的父路径不是目录：{}", op.path)),
                    Err(error) => {
                        return Err(format!(
                            "add 目标的父目录不可用 {}：{}",
                            parent.display(),
                            error
                        ));
                    }
                }
                prepared.push(PreparedOp {
                    path,
                    display_path: op.path.clone(),
                    kind: PreparedKind::Add {
                        content: render_added_file(&op.add_lines),
                    },
                });
            }
            OpKind::Update | OpKind::Delete => {
                let meta = metadata.ok_or_else(|| format!("目标文件不存在：{}", op.path))?;
                if !meta.file_type().is_file() {
                    return Err(format!("目标不是普通文件：{}", op.path));
                }
                if meta.len() > MAX_TEXT_FILE_BYTES {
                    return Err(format!("目标文件超过 2 MiB 文本上限：{}", op.path));
                }
                let original =
                    fs::read(&path).map_err(|error| format!("无法读取 {}：{}", op.path, error))?;
                if original.len() as u64 > MAX_TEXT_FILE_BYTES {
                    return Err(format!("目标文件读取后超过 2 MiB 文本上限：{}", op.path));
                }
                let text = std::str::from_utf8(&original)
                    .map_err(|_| format!("目标不是有效的 UTF-8 文本：{}", op.path))?;

                if matches!(op.kind, OpKind::Delete) {
                    prepared.push(PreparedOp {
                        path,
                        display_path: op.path.clone(),
                        kind: PreparedKind::Delete { original },
                    });
                } else {
                    let new_text = apply_update(text, &op.hunks)
                        .map_err(|reason| format!("{}：{}", op.path, reason))?;
                    prepared.push(PreparedOp {
                        path,
                        display_path: op.path.clone(),
                        kind: PreparedKind::Update {
                            new_content: new_text.into_bytes(),
                            original,
                        },
                    });
                }
            }
        }
    }

    Ok(prepared)
}

fn usable_parent(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

#[derive(Debug, Clone)]
struct TextLine {
    text: String,
    // None 是补丁新增的行；Some("") 是原文中没有换行符的最后一行。
    ending: Option<String>,
}

#[derive(Debug, Clone)]
struct SourceText {
    lines: Vec<TextLine>,
    preferred_ending: String,
}

impl SourceText {
    fn parse(text: &str) -> Self {
        let mut lines = Vec::new();
        let mut preferred_ending = None;

        for piece in text.split_inclusive('\n') {
            let (content, ending) = if let Some(content) = piece.strip_suffix("\r\n") {
                if preferred_ending.is_none() {
                    preferred_ending = Some("\r\n".to_owned());
                }
                (content, "\r\n")
            } else if let Some(content) = piece.strip_suffix('\n') {
                if preferred_ending.is_none() {
                    preferred_ending = Some("\n".to_owned());
                }
                (content, "\n")
            } else {
                (piece, "")
            };
            lines.push(TextLine {
                text: content.to_owned(),
                ending: Some(ending.to_owned()),
            });
        }

        Self {
            lines,
            preferred_ending: preferred_ending.unwrap_or_else(|| "\n".to_owned()),
        }
    }

    fn render(&self) -> String {
        let mut output = String::new();
        let last = self.lines.len().saturating_sub(1);
        for (index, line) in self.lines.iter().enumerate() {
            output.push_str(&line.text);
            let ending = match &line.ending {
                Some(ending) if index != last && ending.is_empty() => {
                    self.preferred_ending.as_str()
                }
                Some(ending) => ending.as_str(),
                None => self.preferred_ending.as_str(),
            };
            output.push_str(ending);
        }
        output
    }
}

#[derive(Debug)]
struct Edit {
    start: usize,
    end: usize,
    replacement: Vec<TextLine>,
}

fn apply_update(text: &str, hunks: &[Hunk]) -> Result<String, String> {
    let source = SourceText::parse(text);
    let mut edits = Vec::with_capacity(hunks.len());

    // 所有块都按原始文本定位。前置块不能改变后续块的唯一定位。
    for (hunk_index, hunk) in hunks.iter().enumerate() {
        let pattern: Vec<&str> = hunk
            .lines
            .iter()
            .filter(|(marker, _)| matches!(marker, ' ' | '-'))
            .map(|(_, line)| line.as_str())
            .collect();

        let anchor_index = match &hunk.anchor {
            Some(anchor) => {
                let positions: Vec<usize> = source
                    .lines
                    .iter()
                    .enumerate()
                    .filter_map(|(index, line)| (line.text == *anchor).then_some(index))
                    .collect();
                if positions.is_empty() {
                    return Err(format!(
                        "第 {} 个 @@ 块的锚点不存在：{}",
                        hunk_index + 1,
                        anchor
                    ));
                }
                if positions.len() != 1 {
                    return Err(format!(
                        "第 {} 个 @@ 块的锚点出现 {} 次，必须唯一：{}",
                        hunk_index + 1,
                        positions.len(),
                        anchor
                    ));
                }
                Some(positions[0])
            }
            None => None,
        };

        let (start, end) = if pattern.is_empty() {
            let anchor_index = anchor_index.ok_or_else(|| {
                format!(
                    "第 {} 个 @@ 块只有新增行；没有上下文或删除行时必须提供锚点",
                    hunk_index + 1
                )
            })?;
            (anchor_index + 1, anchor_index + 1)
        } else {
            let mut matches = Vec::new();
            if pattern.len() <= source.lines.len() {
                for start in 0..=source.lines.len() - pattern.len() {
                    let equal = pattern
                        .iter()
                        .enumerate()
                        .all(|(offset, wanted)| source.lines[start + offset].text == *wanted);
                    if !equal {
                        continue;
                    }
                    let end = start + pattern.len();
                    // 锚点之前的序列不参与选择；序列包含锚点或位于锚点之后有效。
                    let after_anchor = anchor_index.map_or(true, |anchor| end > anchor);
                    if after_anchor {
                        matches.push((start, end));
                    }
                }
            }

            match matches.as_slice() {
                [] => {
                    return Err(format!(
                        "第 {} 个 @@ 块的上下文及删除行序列未找到",
                        hunk_index + 1
                    ));
                }
                [only] => *only,
                many => {
                    return Err(format!(
                        "第 {} 个 @@ 块的上下文及删除行序列在可定位范围内出现 {} 次",
                        hunk_index + 1,
                        many.len()
                    ));
                }
            }
        };

        let mut consumed = start;
        let mut replacement = Vec::new();
        for (marker, line) in &hunk.lines {
            match marker {
                ' ' => {
                    replacement.push(source.lines[consumed].clone());
                    consumed += 1;
                }
                '-' => consumed += 1,
                '+' => replacement.push(TextLine {
                    text: line.clone(),
                    ending: None,
                }),
                _ => unreachable!("validate_ops 已检查正文标记"),
            }
        }
        debug_assert_eq!(consumed, end);
        edits.push(Edit {
            start,
            end,
            replacement,
        });
    }

    edits.sort_by_key(|edit| (edit.start, edit.end));
    for pair in edits.windows(2) {
        let left = &pair[0];
        let right = &pair[1];
        let overlap = right.start < left.end
            || (right.start == left.end && (left.start == left.end || right.start == right.end));
        if overlap {
            return Err("多个 @@ 块修改了相同位置或存在重叠".to_owned());
        }
    }

    let mut result = Vec::new();
    let mut cursor = 0usize;
    for edit in edits {
        result.extend_from_slice(&source.lines[cursor..edit.start]);
        result.extend(edit.replacement);
        cursor = edit.end;
    }
    result.extend_from_slice(&source.lines[cursor..]);

    Ok(SourceText {
        lines: result,
        preferred_ending: source.preferred_ending,
    }
    .render())
}

/// 补丁中的一个 + 行就是一个完整文本行，新增文件统一用换行符结束每一行。
fn render_added_file(lines: &[String]) -> Vec<u8> {
    let mut text = lines.join("\n");
    if !lines.is_empty() {
        text.push('\n');
    }
    text.into_bytes()
}

fn commit_all(prepared: Vec<PreparedOp>) -> Result<Vec<String>, String> {
    let mut summaries = Vec::with_capacity(prepared.len());
    let mut completed = 0usize;

    for (index, op) in prepared.iter().enumerate() {
        let result = match &op.kind {
            PreparedKind::Add { content } => install_temp_file(&op.path, content),
            PreparedKind::Update {
                new_content,
                original,
            } => replace_existing(&op.path, new_content, original),
            PreparedKind::Delete { .. } => fs::remove_file(&op.path)
                .map_err(|error| format!("无法删除 {}：{}", op.path.display(), error)),
        };

        match result {
            Ok(()) => {
                summaries.push(op.summary());
                completed += 1;
            }
            Err(error) => return Err(roll_back(prepared, completed, index, error)),
        }
    }

    Ok(summaries)
}

/// 临时文件写完整后才删除原目标；改名失败会先尝试用 original 恢复目标。
fn replace_existing(path: &Path, content: &[u8], original: &[u8]) -> Result<(), String> {
    let (temp, mut file) = create_temp(path)?;
    if let Err(error) = write_and_sync(&mut file, content) {
        let _ = fs::remove_file(&temp);
        return Err(format!("无法写入临时文件 {}：{}", temp.display(), error));
    }
    drop(file);

    if let Err(error) = fs::remove_file(path) {
        let _ = fs::remove_file(&temp);
        return Err(format!("无法删除原文件 {}：{}", path.display(), error));
    }

    if let Err(rename_error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return match install_temp_file(path, original) {
            Ok(()) => Err(format!(
                "无法改名替换 {}：{}；原文件已恢复",
                path.display(),
                rename_error
            )),
            Err(restore_error) => Err(format!(
                "无法改名替换 {}：{}；恢复原文件也失败：{}",
                path.display(),
                rename_error,
                restore_error
            )),
        };
    }
    Ok(())
}

fn install_temp_file(path: &Path, content: &[u8]) -> Result<(), String> {
    let (temp, mut file) = create_temp(path)?;
    if let Err(error) = write_and_sync(&mut file, content) {
        let _ = fs::remove_file(&temp);
        return Err(format!("无法写入临时文件 {}：{}", temp.display(), error));
    }
    drop(file);

    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(format!("无法改名写入 {}：{}", path.display(), error));
    }
    Ok(())
}

fn create_temp(path: &Path) -> Result<(PathBuf, File), String> {
    let parent = usable_parent(path);
    for _ in 0..100 {
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let name = format!(".core-patch-{}-{}.tmp", std::process::id(), sequence);
        let temp = parent.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "无法在 {} 创建临时文件：{}",
                    parent.display(),
                    error
                ));
            }
        }
    }
    Err(format!("无法在 {} 创建不重名的临时文件", parent.display()))
}

fn write_and_sync(file: &mut File, content: &[u8]) -> io::Result<()> {
    file.write_all(content)?;
    file.sync_all()
}

/// 提交失败项自己负责撤销半完成状态，因此这里只逆序回滚已经完成的项。
fn roll_back(
    prepared: Vec<PreparedOp>,
    completed: usize,
    failed_index: usize,
    original_error: String,
) -> String {
    let mut rollback_errors = Vec::new();

    for op in prepared[..completed].iter().rev() {
        let result = match &op.kind {
            PreparedKind::Add { .. } => fs::remove_file(&op.path)
                .map_err(|error| format!("无法删除已新增的 {}：{}", op.path.display(), error)),
            PreparedKind::Update { original, .. } | PreparedKind::Delete { original } => {
                restore_file(&op.path, original)
            }
        };
        if let Err(error) = result {
            rollback_errors.push(error);
        }
    }

    let failed_path = prepared
        .get(failed_index)
        .map(|op| op.display_path.as_str())
        .unwrap_or("<未知文件>");

    if rollback_errors.is_empty() {
        format!(
            "操作失败（{}）：{}；此前完成的 {} 项已回滚",
            failed_path, original_error, completed
        )
    } else {
        format!(
            "操作失败（{}）：{}；回滚未能完成：{}",
            failed_path,
            original_error,
            rollback_errors.join("；")
        )
    }
}

/// 回滚时目标可能已被替换或删除，因此先写临时文件，再按需删除当前目标并改名。
fn restore_file(path: &Path, original: &[u8]) -> Result<(), String> {
    let (temp, mut file) = create_temp(path)?;
    if let Err(error) = write_and_sync(&mut file, original) {
        let _ = fs::remove_file(&temp);
        return Err(format!("无法准备 {} 的回滚文件：{}", path.display(), error));
    }
    drop(file);

    match fs::symlink_metadata(path) {
        Ok(_) => {
            if let Err(error) = fs::remove_file(path) {
                let _ = fs::remove_file(&temp);
                return Err(format!(
                    "无法移除 {} 的当前内容以回滚：{}",
                    path.display(),
                    error
                ));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            let _ = fs::remove_file(&temp);
            return Err(format!("无法检查 {} 以回滚：{}", path.display(), error));
        }
    }

    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(format!("无法改名恢复 {}：{}", path.display(), error));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "core-patch-test-{}-{}-{}",
                name,
                std::process::id(),
                nonce
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn add_update_delete_multiple_files() {
        let temp = TempDir::new("multi");
        let added = temp.0.join("new.txt");
        let updated = temp.0.join("old.txt");
        let deleted = temp.0.join("gone.txt");
        fs::write(&updated, "head\nold\ntail\n").unwrap();
        fs::write(&deleted, "bye\n").unwrap();

        let text = format!(
            "=== patch ===\n--- add: {}\n+你好\n+new\n--- update: {}\n@@ head\n head\n-old\n+new middle\n tail\n--- delete: {}\n=== end ===\n",
            added.display(), updated.display(), deleted.display()
        );
        let ops = parse_patch(&text).unwrap();
        assert_eq!(apply_ops(&ops).unwrap().len(), 3);
        assert_eq!(fs::read_to_string(added).unwrap(), "你好\nnew\n");
        assert_eq!(
            fs::read_to_string(updated).unwrap(),
            "head\nnew middle\ntail\n"
        );
        assert!(!deleted.exists());
    }

    #[test]
    fn failed_location_changes_nothing() {
        let temp = TempDir::new("transaction");
        let added = temp.0.join("would-be-new.txt");
        let updated = temp.0.join("existing.txt");
        fs::write(&updated, "same\nvalue\nsame\nvalue\n").unwrap();
        let text = format!(
            "=== patch ===\n--- add: {}\n+must not be created\n--- update: {}\n@@\n same\n-value\n+changed\n=== end ===\n",
            added.display(), updated.display()
        );
        let ops = parse_patch(&text).unwrap();
        let error = apply_ops(&ops).unwrap_err();
        assert!(error.contains("出现 2 次"));
        assert!(!added.exists());
        assert_eq!(
            fs::read_to_string(updated).unwrap(),
            "same\nvalue\nsame\nvalue\n"
        );
    }

    #[test]
    fn non_unique_original_sequence_is_rejected() {
        let temp = TempDir::new("ambiguous");
        let file = temp.0.join("ambiguous.txt");
        fs::write(&file, "same\nvalue\nsame\nvalue\n").unwrap();
        let text = format!(
            "=== patch ===\n--- update: {}\n@@\n same\n-value\n+changed\n=== end ===\n",
            file.display()
        );
        let ops = parse_patch(&text).unwrap();
        assert!(apply_ops(&ops).unwrap_err().contains("出现 2 次"));
        assert_eq!(
            fs::read_to_string(file).unwrap(),
            "same\nvalue\nsame\nvalue\n"
        );
    }

    #[test]
    fn invalid_syntax_is_rejected() {
        let missing_end = "=== patch ===\n--- delete: C:\\tmp\\gone.txt\n";
        assert!(parse_patch(missing_end)
            .unwrap_err()
            .contains("=== end ==="));

        let bad_update_line =
            "=== patch ===\n--- update: C:\\tmp\\a.txt\n@@\nnot-marked\n=== end ===\n";
        assert!(parse_patch(bad_update_line)
            .unwrap_err()
            .contains("空格、- 或 +"));
    }

    #[test]
    fn unique_anchor_selects_the_intended_sequence() {
        let temp = TempDir::new("anchor");
        let file = temp.0.join("anchor.txt");
        fs::write(&file, "first\nsame\ntarget\nsecond\nsame\ntarget\n").unwrap();
        let text = format!(
            "=== patch ===\n--- update: {}\n@@ second\n same\n-target\n+selected\n=== end ===\n",
            file.display()
        );
        let ops = parse_patch(&text).unwrap();
        apply_ops(&ops).unwrap();
        assert_eq!(
            fs::read_to_string(file).unwrap(),
            "first\nsame\ntarget\nsecond\nsame\nselected\n"
        );
    }

    #[test]
    fn duplicate_paths_and_limits_are_rejected() {
        let duplicate = "=== patch ===\n\
                         --- delete: C:\\tmp\\x.txt\n\
                         --- delete: c:/TMP/X.TXT\n\
                         === end ===\n";
        assert!(parse_patch(duplicate).unwrap_err().contains("出现多次"));

        let too_long = " ".repeat(MAX_PATCH_CHARS + 1);
        assert!(parse_patch(&too_long).unwrap_err().contains("补丁过长"));

        let mut text = String::from("=== patch ===\n");
        for number in 0..=MAX_PATCH_FILES {
            text.push_str(&format!("--- delete: C:\\tmp\\{}.txt\n", number));
        }
        text.push_str("=== end ===\n");
        assert!(parse_patch(&text).unwrap_err().contains("超过上限"));
    }

    #[test]
    fn multiple_hunks_use_original_coordinates() {
        let temp = TempDir::new("hunks");
        let file = temp.0.join("hunks.txt");
        fs::write(&file, "a\none\nb\ntwo\nc\n").unwrap();
        let ops = vec![FileOp {
            kind: OpKind::Update,
            path: file.to_string_lossy().into_owned(),
            add_lines: Vec::new(),
            hunks: vec![
                Hunk {
                    anchor: Some("a".to_owned()),
                    lines: vec![('-', "one".to_owned()), ('+', "ONE".to_owned())],
                },
                Hunk {
                    anchor: Some("b".to_owned()),
                    lines: vec![('-', "two".to_owned()), ('+', "ONE".to_owned())],
                },
            ],
        }];
        apply_ops(&ops).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "a\nONE\nb\nONE\nc\n");
    }
}
