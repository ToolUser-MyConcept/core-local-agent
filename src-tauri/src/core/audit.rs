//! 审计日志（Rust 核心）：JSONL，5MB×5 轮转，>30 天清理，写前脱敏。
//! 与 Python executor.audit 同格式同文件（~/.wbagent/audit.log）。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use super::policy::redact;

pub const AUDIT_MAX_BYTES: u64 = 5 * 1024 * 1024;
pub const AUDIT_KEEP: u32 = 5;
pub const AUDIT_KEEP_DAYS: u64 = 30;

pub struct AuditLog {
    path: PathBuf,
    lock: Mutex<()>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Unix 秒 -> "YYYY-MM-DD HH:MM:SS"（UTC+8，与用户时区一致）。
pub fn format_ts(secs: u64) -> String {
    let t = secs + 8 * 3600;
    let (days, rem) = (t / 86400, t % 86400);
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // civil-from-days (Howard Hinnant)
    let z = days as i64 + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}:{s:02}")
}

impl AuditLog {
    pub fn new(agent_dir: PathBuf) -> Self {
        AuditLog { path: agent_dir.join("audit.log"), lock: Mutex::new(()) }
    }

    fn rotate(&self) {
        if let Ok(meta) = fs::metadata(&self.path) {
            if meta.len() >= AUDIT_MAX_BYTES {
                let oldest = format!("{}.{}", self.path.display(), AUDIT_KEEP);
                let _ = fs::remove_file(&oldest);
                for i in (1..AUDIT_KEEP).rev() {
                    let src = format!("{}.{}", self.path.display(), i);
                    let dst = format!("{}.{}", self.path.display(), i + 1);
                    let _ = fs::rename(&src, &dst);
                }
                let _ = fs::rename(&self.path, format!("{}.1", self.path.display()));
            }
        }
        let cutoff = now_secs().saturating_sub(AUDIT_KEEP_DAYS * 86400);
        for i in 1..=AUDIT_KEEP {
            let p = format!("{}.{}", self.path.display(), i);
            if let Ok(meta) = fs::metadata(&p) {
                if let Ok(mtime) = meta.modified() {
                    if let Ok(d) = mtime.duration_since(UNIX_EPOCH) {
                        if d.as_secs() < cutoff {
                            let _ = fs::remove_file(&p);
                        }
                    }
                }
            }
        }
    }

    pub fn write(&self, action: &str, detail: &str, mode: &str, decision: &str, result: &str) {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        self.rotate();
        let rec = serde_json::json!({
            "ts": format_ts(now_secs()),
            "action": action,
            "detail": redact(detail).chars().take(500).collect::<String>(),
            "mode": mode,
            "decision": decision,
            "result": redact(result).chars().take(300).collect::<String>(),
            "src": "rust-core",
        });
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&self.path) {
            let _ = writeln!(f, "{rec}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ts_format() {
        // 2026-12-15 09:00:00 CST = 01:00 UTC
        assert_eq!(format_ts(1797296400), "2026-12-15 09:00:00");
    }
    #[test]
    fn audit_writes_and_redacts() {
        let dir = std::env::temp_dir().join(format!("core-audit-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let log = AuditLog::new(dir.clone());
        log.write("run_command", "echo sk-1234567890abcdefghij", "approve", "approved", "");
        let text = fs::read_to_string(dir.join("audit.log")).unwrap();
        assert!(text.contains("approved"));
        assert!(!text.contains("1234567890abcdefghij"));
        let _ = fs::remove_dir_all(&dir);
    }
}
